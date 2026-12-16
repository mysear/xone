#!/usr/bin/env python3
"""Fixed public Solana RPC -> normal Rust parser -> normal router differential.

Account bytes, Clock and blockhash remain exactly as captured. The loopback RPC
answers only the fixed bank and explicitly captured addresses. No account/header
repair, transaction submission, typed-pool injection, or quote result fallback.
"""
import argparse
import base64
from contextlib import ExitStack, contextmanager
import copy
import hashlib
from http.client import HTTPException
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import socket
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request

from r01_public_catalog_solana_rebuild import ROOT,BASE,LOADER,VerificationError,require,digest,b58encode,b58decode
from r01_public_catalog_solana_rebuild import canonical_json_digest
from r01_public_catalog_solana_bank import TOKEN,CLOCK,GENESIS,WSOL,account_bytes,load_reference,verify_rpc_record,validate_capture,verify_saved_execution,execution_quantities,replay_selected_quantities,program_payload
from r01_public_catalog_solana_bank import CATALOG, parse_pool, rpc_read, run_native
from solana_finalized_history import (
    ARCHIVE_BYTES, CAPACITY_ARCHIVE_BYTES, archive_prefix, read_witness_record, serve_archive, verify_archived_pages,
)

CLMM_WINDOWS=('full-captured','nearest-three')
CHAIN='solana:mainnet-beta'
FRESHNESS=315360000000
MAX_HISTORY_PARALLEL_PAGES = 32
BANK_DIRECTORY = BASE / 'solana-rebuild'
SPECS={'cpmm':('cpmm-sourcebank-correct','raydium-cpmm-creator','raydium_cpmm'),
       'cpmm-legacy':('cpmm-legacy-sourcebank','raydium-cpmm-legacy','raydium_cpmm'),
       'clmm':('clmm-sourcebank','raydium-clmm-rewards','raydium_clmm'),
       'orca':('orca-sourcebank','orca-whirlpools-rewards','orca_whirlpool')}
DEFAULT_LABELS = ('cpmm', 'clmm', 'orca')
CPMM_LABELS = ('cpmm', 'cpmm-legacy')

@contextmanager
def archived_live_bank_inputs():
    def open_archive(name, sha256):
        path = BASE / 'evidence' / name
        require(digest(path.read_bytes()) == sha256, 'live-sourcebank-archive-hash:' + name)
        return tarfile.open(path, 'r:gz')

    def member_bytes(archive, path):
        member = archive.getmember(path.as_posix())
        require(member.isfile(), 'live-sourcebank-archive-member:' + path.as_posix())
        with archive.extractfile(member) as source:
            return source.read()

    with tempfile.TemporaryDirectory(prefix='xone-solana-live-inputs-') as directory, ExitStack() as stack:
        root = Path(directory)
        deployment = stack.enter_context(open_archive(
            'eight-chain-deployments-2026-11-28.tar.gz',
            'd7dfea4ce9388f7be14c7555501b72577486f31a525a17e45ea03eec1e419b23',
        ))
        snapshots = stack.enter_context(open_archive(
            'solana-bank-recapture-2026-11-28.tar.gz',
            '22f4bc4c5f749078a3e47276b8237bcef3761385406066c226408bebb2f6d4aa',
        ))
        relative_base = BASE.relative_to(ROOT)
        recapture = relative_base / 'solana-rebuild/recapture-2026-11-28'
        catalog = root / 'catalog.json'
        catalog.write_bytes(member_bytes(deployment, relative_base / 'recapture-2026-11-28.JK5g7GVQ/catalog.json'))
        for label in DEFAULT_LABELS:
            folder, _, _ = SPECS[label]
            destination = root / folder / 'sourcebank.json'
            destination.parent.mkdir()
            destination.write_bytes(member_bytes(snapshots, recapture / folder / destination.name))

        def read_reference(ref):
            path = Path(ref['path'])
            require(path.is_relative_to(recapture) and '..' not in path.parts, 'live-sourcebank-reference-scope')
            raw = member_bytes(snapshots, path)
            require(digest(raw) == ref['sha256'] and len(raw) == ref['bytes'], 'live-sourcebank-reference-hash')
            return json.loads(raw)

        yield {'bank_directory': root, 'catalog': catalog, 'reference_reader': read_reference}


def sourcebank_block(record, slot):
    verified = verify_rpc_record(record)
    params = verified['params']
    require(verified['method'] == 'getBlock' and isinstance(params, list) and len(params) == 2
            and type(params[0]) is int and params[0] == slot and isinstance(params[1], dict)
            and params[1].get('commitment', 'finalized') == 'finalized', 'fixed-bank-block-request')
    block = verified['response'].get('result')
    require(isinstance(block, dict), 'fixed-bank-block-missing')
    parent = block.get('parentSlot')
    require(type(parent) is int and 0 <= parent < slot, 'fixed-bank-parent-slot')
    for field in ('blockhash', 'previousBlockhash'):
        value = block.get(field)
        require(isinstance(value, str) and len(b58decode(value)) == 32, 'fixed-bank-block-hash:' + field)
    return block


class FixedBankRPC:
    def __init__(self,label,*,clmm_window='full-captured',bank_directory=BANK_DIRECTORY,catalog=CATALOG,reference_reader=None):
        require(clmm_window in CLMM_WINDOWS,'unsupported-clmm-window')
        self.clmm_window=clmm_window
        require(label in SPECS,'unsupported-process-case')
        self.label=label;folder,_,_=SPECS[label]
        self.sourcebank=bank_directory/folder/'sourcebank.json'
        self.manifest=json.loads(self.sourcebank.read_text())
        read_reference = reference_reader or load_reference
        self.accounts,self.binding,self.clock=validate_capture(self.manifest,catalog=catalog,reference_reader=reference_reader)
        self.slot=self.binding['observed_context_slot']
        self.block=sourcebank_block(read_reference(self.manifest['block']), self.slot)
        self.genesis=verify_rpc_record(read_reference(self.manifest['genesis']))['response']['result']
        require(self.genesis==GENESIS,'fixed-bank-genesis')
        require(self.manifest['pool']['mint_a']==WSOL,'bounded-case-requires-WSOL-input')
        self.trace=[];self.lock=threading.Lock()

    def token_identity(self):
        program=self.accounts[TOKEN];raw=account_bytes(program);payload=program_payload(TOKEN,self.accounts,self.slot)
        identity={'program':TOKEN,'owner':program['owner'],'program_account_sha256':digest(raw)}
        if program['owner']==LOADER:
            require(len(raw)==36 and raw[:4]==(2).to_bytes(4,'little'),'token-upgradeable-program-header')
            pd=b58encode(raw[4:]);require(pd in self.accounts and self.accounts[pd] is not None,'uncaptured-token-programdata')
            data=account_bytes(self.accounts[pd]);require(data[:4]==(3).to_bytes(4,'little'),'token-programdata-header')
            identity.update(programdata=pd,upgrade_slot=int.from_bytes(data[4:12],'little'),payload_sha256=digest(payload),payload_bytes=len(payload))
        else:
            require(raw.startswith(b'\x7fELF'),'token-inline-ELF-required');identity.update(programdata=None,payload_sha256=digest(payload),payload_bytes=len(payload))
        return identity

    def dispatch(self,method,params):
        if method=='getGenesisHash':return self.genesis
        if method=='getMultipleAccounts':
            require(isinstance(params,list) and len(params)==2,'rpc-params')
            ids,options=params
            require(isinstance(ids,list) and 0<len(ids)<=100,'rpc-account-limit')
            require(options.get('encoding')=='base64' and options.get('commitment')=='finalized','fixed-rpc-finalized-base64')
            require(type(options.get('minContextSlot',0)) is int and options.get('minContextSlot',0)<=self.slot,'fixed-bank-min-context-unavailable')
            missing=[key for key in ids if key not in self.accounts]
            require(not missing,'uncaptured-accounts:'+','.join(missing))
            return {'context':{'slot':self.slot},'value':[copy.deepcopy(self.accounts[key]) for key in ids]}
        if method=='getBlock':
            require(len(params)>=1 and type(params[0]) is int and params[0]==self.slot,'uncaptured-bank-slot')
            if len(params)>1:require(params[1].get('commitment','finalized')=='finalized','fixed-rpc-finalized-block')
            return copy.deepcopy(self.block)
        raise VerificationError('unsupported-readonly-rpc:'+method)

    def serve(self,port=0):
        fixture=self
        class Handler(BaseHTTPRequestHandler):
            def log_message(self,*args):pass
            def do_POST(self):
                started=time.time();request={}
                try:
                    length=int(self.headers.get('Content-Length','0'));require(0<length<=65536,'rpc-request-budget')
                    request=json.loads(self.rfile.read(length));result=fixture.dispatch(request['method'],request.get('params',[]));response={'jsonrpc':'2.0','id':request.get('id'),'result':result}
                except Exception as error:response={'jsonrpc':'2.0','id':request.get('id'),'error':{'code':-32004,'message':str(error)}}
                raw=json.dumps(response,separators=(',',':')).encode()
                with fixture.lock:fixture.trace.append({'observed_at_unix':started,'request':request,'response_sha256':digest(raw),'response_bytes':len(raw),'error':response.get('error'),'fixed_slot':fixture.slot})
                self.send_response(200);self.send_header('Content-Type','application/json');self.send_header('Content-Length',str(len(raw)));self.end_headers()
                try:self.wfile.write(raw)
                except (BrokenPipeError,ConnectionResetError):pass
        server=ThreadingHTTPServer(('127.0.0.1',port),Handler)
        threading.Thread(target=server.serve_forever,daemon=True).start()
        return server


def tick_window_declaration(fixture):
    """Declare parser coverage without changing the captured RPC/native inputs.

    declaration_sha256 is a harness commitment, distinct from production's
    pool-ID-only scope_hash. It binds every selected array to its original bytes.
    """
    m=fixture.manifest;pool=m['pool'];captured=sorted(m.get('extras',{}).get('tick_arrays',[]),key=lambda t:t['start'])
    require(len({t['start'] for t in captured})==len(captured),'duplicate-captured-array-start')
    require(len({t['address'] for t in captured})==len(captured),'duplicate-captured-array-address')
    rows=[]
    for t in captured:
        require(t['address'] in fixture.accounts and fixture.accounts[t['address']] is not None,'window-array-not-captured:'+t['address'])
        rows.append({'start':t['start'],'address':t['address'],'raw_account_sha256':digest(account_bytes(fixture.accounts[t['address']]))})
    selected=rows;span=None
    if fixture.label not in CPMM_LABELS:
        span=(60 if fixture.label=='clmm' else 88)*pool['tick_spacing']
        require(span>0,'window-tick-spacing')
        require(all(t['start']%span==0 for t in rows),'window-array-alignment')
        if fixture.label=='clmm' and fixture.clmm_window=='nearest-three':
            center=pool['tick_current']//span*span;starts=[center-span,center,center+span]
            indexed={t['start']:t for t in rows}
            require(all(start in indexed for start in starts),'nearest-three-array-not-captured')
            selected=[indexed[start] for start in starts]
        require(bool(selected),'empty-tick-window')
        require(all(b['start']-a['start']==span for a,b in zip(selected,selected[1:])),'window-array-sequence')
        require(selected[0]['start']<=pool['tick_current']<selected[-1]['start']+span,'window-current-tick-outside')
    declaration={'requested_clmm_window':fixture.clmm_window,'effective_clmm_window':fixture.clmm_window if fixture.label=='clmm' else 'not-applicable',
        'pool':pool['pool'],'sourcebank_sha256':digest(fixture.sourcebank.read_bytes()),'sourcebank_slot':fixture.slot,
        'clock_account_sha256':digest(account_bytes(fixture.accounts[CLOCK])),
        'captured_arrays':rows,'declared_arrays':selected,'declared_starts':[t['start'] for t in selected],
        'tick_current':pool.get('tick_current'),'tick_spacing':pool.get('tick_spacing'),'array_span':span,
        'tick_lower_inclusive':selected[0]['start'] if selected else None,
        'tick_upper_exclusive':selected[-1]['start']+span if selected else None,
        'input_amount':1000000,'mint_in':WSOL,'mint_out':pool['mint_b'],
        'whole_pool_or_all_inputs_claimed':False,'window_outside_liquidity_assumed_zero':False,
        'native_replay_account_scope':'unchanged full captured superset'}
    declaration['declaration_sha256']=digest(json.dumps(declaration,sort_keys=True,separators=(',',':')).encode())
    return declaration


def observe_window_scope(fixture,baseline,quote=None):
    """Bind the declared arrays to the actual normal Parser baseline and quote."""
    declaration=tick_window_declaration(fixture);pools=baseline['pools']
    require(len(pools)==1 and pools[0]['pool_id']==declaration['pool'],'window-normal-pool-scope')
    expected=digest(json.dumps([declaration['pool']],separators=(',',':')).encode())
    scope=baseline['reference']['scope_hash'];require(scope==expected,'window-production-pool-scope-hash')
    if fixture.label not in CPMM_LABELS:
        decoded=pools[0][SPECS[fixture.label][2]]['tick_arrays']
        actual=[{'start':t['start_tick_index'],'address':t['address']} for t in decoded]
        wanted=[{k:t[k] for k in ('start','address')} for t in declaration['declared_arrays']]
        require(actual==wanted,'window-normal-decoded-array-scope')
    quote_scope=None if quote is None else quote['snapshotRef']['scope_hash']
    if quote is not None:require(quote_scope==scope,'window-normal-quote-scope')
    return {'declaration_sha256':declaration['declaration_sha256'],'parser_scope_hash':scope,'quote_scope_hash':quote_scope,
        'production_scope_hash_includes_tick_window':False,'production_scope_hash_basis':'SHA256(canonical JSON of sorted pool IDs)',
        'parser_baseline_body_sha256':digest(json.dumps(baseline,sort_keys=True,separators=(',',':')).encode()),
        'decoded_arrays_match_declaration':True}


def pool_config(fixture):
    m=fixture.manifest;p=m['pool'];row=m['catalog_row'];label=fixture.label;_,profile,key=SPECS[label]
    # These are normal protocol decoders, selected for the actual captured
    # initialized reward state. The raw accounts are never converted to a typed
    # fixture pool or rewritten to fit a profile.
    accounts=[p['pool'],p['vault_a'],p['vault_b'],p['config'],p['mint_a'],p['mint_b']]
    if label=='clmm':accounts.append(p['observation'])
    raw=account_bytes(fixture.accounts[p['pool']]);config=account_bytes(fixture.accounts[p['config']])
    if label == 'cpmm-legacy':
        require(row['protocol'] == 'raydium-cpmm' and len(raw) == 637 and len(config) == 236
                and not any(raw[389:]) and not any(config[108:]),
                'legacy-cpmm-source-layout')
    fee=int.from_bytes(config[12:20],'little') if label in CPMM_LABELS else int.from_bytes(config[47:51],'little') if label=='clmm' else int.from_bytes(raw[45:47],'little')
    token=fixture.token_identity()
    identity={'expected_programdata':row['upgrade']['programdata'],'expected_program_code_sha256':row['runtime']['sha256'],'expected_deployed_slot':row['upgrade']['slot'],'expected_token_program_code_sha256':token['payload_sha256']}
    if token['programdata'] is not None:
        identity['token_program_upgrade']={'programdata':token['programdata'],'deployed_slot':token['upgrade_slot']}
    if label not in CPMM_LABELS:
        identity.update(tick_array_starts=tick_window_declaration(fixture)['declared_starts'],max_steps=8192)
    return {'id':p['pool'],'protocol':profile,'token0':p['mint_a'],'token1':p['mint_b'],'fee_numerator':fee,'fee_denominator':1000000,'program_id':row['address'],'accounts':accounts,key:identity}


def make_configs(fixture,directory,rpc_url,parser_port,router_port,token):
    require(rpc_url.startswith('http://127.0.0.1:'),'loopback-only-fixture')
    from configuration import config_for
    chain={'key':CHAIN,'owner_service':'chain-parser-rust','assignment_version':1,'genesis_hash':GENESIS,'rpc_urls':[rpc_url],'pools':[pool_config(fixture)],'confirmation_tag':'finalized','auto_reorg_window':128}
    configs={}
    for alias,name,port in [('parser','chain-parser-rust',parser_port),('router','dex-router',router_port)]:
        c=config_for(name,directory/alias,token,port);c['service']['mode']='rpc';c['chains']=[copy.deepcopy(chain)]
        c['startup']['max_baseline_age_ms']=FRESHNESS;c['logging']['level']='info'
        c['journal'].update(transport='http-development',source_urls=[f'http://127.0.0.1:{parser_port}'],poll_interval_ms=1000,request_timeout_ms=15000,max_payload_bytes=32*1024*1024)
        c['control'].update(backend='disabled',dsn_file='',instance_id='r01-solana-'+alias)
        if alias=='router':
            c['journal']['source_auth_tokens']={f'http://127.0.0.1:{parser_port}':token}
            c['chains'][0].update(rpc_urls=[],pools=[])
            c['routing'].update(max_hops=1,max_splits=1,max_state_age_ms=FRESHNESS,quote_ttl_ms=60000,route_activation_cost='0')
            c['api'].update(quote_timeout_ms=10000,quote_concurrency=1)
        configs[alias]=c
    return configs


def decimal_amount(value,name):
    require(isinstance(value,str) and re.fullmatch(r'0|[1-9][0-9]*',value) is not None,'invalid-quote-'+name)
    return int(value)


def compare_quote(quote,reference):
    require(quote.get('consumedIn')=='1000000' and quote.get('refund')=='0','normal-quote-input-not-fully-consumed')
    for key in ('pool_gross','recipient_token_delta'):require(type(reference[key]) is int and reference[key]>=0,'reference-quantity-integer:'+key)
    gross=decimal_amount(quote.get('grossBuyAmount'),'pool-gross')
    net_value=quote.get('netBuyAmountEstimate')
    fee_net=None if net_value is None else decimal_amount(net_value,'after-chain-fees')
    return {'r01_pool_gross_verified':gross==reference['pool_gross'],'quantities':{
        'pool_gross':{'quantity_basis':'pool_gross','router_value':gross,'reference_value':reference['pool_gross'],'delta':gross-reference['pool_gross'],'verified':gross==reference['pool_gross']},
        'recipient_token_delta':{'quantity_basis':'recipient_token_delta','reference_value':reference['recipient_token_delta'],'router_selected_replay_value':None,'verified':False,'reason':'requires selected plan quantity replay; not inferred from gross or gas-net'},
        'after_chain_fees':{'quantity_basis':'after_chain_fees_unavailable' if fee_net is None else 'after_chain_fees_reported_uncompared','value':fee_net,'reference_value':None,'verified':False,'reason':quote.get('costs',{}).get('unavailableReason','outside_R01_no_chain_fee_reference')}},'after_chain_fees_used_to_grant_R01_qualification':False}


def plan_hash(plan):
    fields={k:plan[k] for k in ['context','snapshot','allocation','min_buy_amount','economic_policy_hash']}
    return canonical_json_digest(fields)


def selected_plan_quantities(quote,evidence,fixture,native):
    require(evidence.get('expired') is False and evidence.get('snapshot_valid') is True,'normal-plan-expired-or-invalid')
    require(evidence.get('quote')==quote,'normal-plan-quote-substitution')
    plan=evidence['execution_plan'];require(plan_hash(plan)==plan['plan_hash']==quote['planHash'],'normal-plan-hash-mismatch')
    context=plan['context'];allocation=plan['allocation'];pool=fixture.manifest['pool'];row=fixture.manifest['catalog_row']
    expected_context={'chain_key':CHAIN,'caller':native['payer'],'recipient':native['recipient'],'sell_token':WSOL,'buy_token':pool['mint_b']}
    require(all(context.get(k)==v for k,v in expected_context.items()),'normal-plan-context-mismatch')
    require(plan['snapshot']==quote['snapshotRef'],'normal-plan-snapshot-substitution')
    block=plan['snapshot']['block'];require(block.get('chain_key')==CHAIN and block.get('number_or_slot')==fixture.slot and block.get('hash')==fixture.block['blockhash'],'normal-plan-fixed-bank-binding')
    require(allocation['sell_amount']=='1000000' and allocation['refund']=='0' and quote['consumedIn']=='1000000' and quote['refund']=='0','normal-plan-input-consumption')
    routes=allocation['routes'];require(len(routes)==1 and quote['routes']==routes,'normal-plan-single-route-required')
    route=routes[0];path=route['path'];require(len(path['edges'])==1 and path['tokens']==[WSOL,pool['mint_b']],'normal-plan-single-hop-required')
    edge=path['edges'][0];require(edge['pool_id']==pool['pool'] and edge['zero_for_one'] is True and edge['to']==pool['mint_b'],'normal-plan-pool-direction')
    if edge.get('from_token') is not None:require(edge['from_token']==WSOL,'normal-plan-edge-input')
    if edge.get('protocol'):require(edge['protocol']==SPECS[fixture.label][1],'normal-plan-protocol')
    gross=decimal_amount(quote['grossBuyAmount'],'pool-gross')
    require(route['amount_in']==path['amount_in']==allocation['sell_amount'] and route['amount_out']==path['amount_out']==allocation['gross_buy_amount']==quote['grossBuyAmount'],'normal-plan-route-amounts')
    bps=context['slippage_bps'];require(type(bps) is int and bps==50,'normal-plan-bounded-slippage')
    minimum=decimal_amount(plan['min_buy_amount'],'min-output');require(minimum==gross*(10000-bps)//10000 and quote['minBuyAmount']==plan['min_buy_amount'],'normal-plan-exact-slippage-floor')
    return {'plan_hash':plan['plan_hash'],'pool':pool['pool'],'program':row['address'],'programdata':row['upgrade']['programdata'],'upgrade_slot':row['upgrade']['slot'],'full_payload_sha256':row['runtime']['sha256'],'sourcebank_slot':fixture.slot,'blockhash':fixture.block['blockhash'],'caller':context['caller'],'recipient':context['recipient'],'mint_in':WSOL,'mint_out':pool['mint_b'],'zero_for_one':True,'amount_in':int(route['amount_in']),'minimum_amount_out':minimum,'router_pool_gross':gross,'optimizer_after_route_activation_cost':{'quantity_basis':'after_configured_route_activation_cost','value':allocation['net_buy_amount'],'used_as_chain_fee_net':False},'production_instruction_provided':False,'quantity_basis':['pool_gross','recipient_token_delta','after_chain_fees_unavailable']}


def execution_adapter_trigger():
    anchors=[('dex-router/crates/quote-api/src/lib.rs','xone_simulation::verify(&cached.plan).map_err(failure)?;'),('dex-router/crates/simulation/src/lib.rs','Err(err("INDEPENDENT_SIMULATION_UNAVAILABLE"))'),('dex-router/crates/execution-plan/src/lib.rs','pub struct Plan {')]
    findings=[]
    for path,anchor in anchors:
        raw=(ROOT/path).read_bytes();lines=raw.decode().splitlines();matching=[i+1 for i,line in enumerate(lines) if anchor in line]
        findings.append({'path':path,'sha256':digest(raw),'anchor':anchor,'observed_line_numbers':matching})
    return {'production_solana_instruction_available':False,'source_findings':findings,'scope':'observed Plan/build/verify source branches plus actual HTTP build response; no new production adapter implemented'}


def router_scope_ready(response,reference):
    return response.get('http_status')==200 and response.get('body',{}).get('ready') is True and response['body'].get('snapshot_ref')==reference


def free_port():
    with socket.socket() as s:s.bind(('127.0.0.1',0));return s.getsockname()[1]


def read_http(url,token,body=None,timeout=3,*,capture_request_id=False):
    req=urllib.request.Request(url,data=None if body is None else json.dumps(body).encode(),headers={'Authorization':'Bearer '+token,'Content-Type':'application/json'})
    try:
        with urllib.request.urlopen(req,timeout=timeout) as response:
            raw=response.read(32*1024*1024);code=response.status
            if capture_request_id:headers=response.headers
    except urllib.error.HTTPError as error:
        raw=error.read(32*1024*1024);code=error.code
        if capture_request_id:headers=error.headers
    except Exception as error:return {'http_status':None,'error':str(error)}
    try:value=json.loads(raw)
    except ValueError:value={'raw_text':raw.decode(errors='replace')}
    result={'http_status':code,'body':value,'body_sha256':digest(raw),'raw_body_base64':base64.b64encode(raw).decode()}
    if capture_request_id:
        ids=headers.get_all('x-request-id',[])
        require(len(ids)==1 and ids[0].strip(),'normal-http-request-id')
        result['request_id']=ids[0]
    return result


def pin_binary(source,cache):
    raw=source.read_bytes();h=digest(raw);require(source.read_bytes()==raw,'normal-binary-changed-while-copying')
    target=cache/(source.name+'-'+h);cache.mkdir(parents=True,exist_ok=True)
    if not target.exists():
        with tempfile.NamedTemporaryFile(dir=cache) as staged:
            staged.write(raw)
            staged.flush()
            os.fchmod(staged.fileno(),0o755)
            try:
                os.link(staged.name,target)
            except FileExistsError:
                pass
    require(digest(target.read_bytes())==h,'normal-binary-copy-hash')
    return source,{'source':str(source),'archived_identical_bytes':str(target),'path':str(source),'sha256':h,'bytes':len(raw),'source_mtime_ns':source.stat().st_mtime_ns,'mode':'normal-production-binary; no fixture-parser'}


def quote_grid_request(pool, a_to_b, exact_out):
    sell, buy = pool['mint_a'], pool['mint_b']
    if not a_to_b:
        sell, buy = buy, sell
    amounts = {'buyAmount': '15000', 'maxSellAmount': '1000000'} if exact_out else {'sellAmount': '1000000'}
    return {'chainKey': CHAIN, 'kind': 'EXACT_OUT' if exact_out else 'EXACT_IN',
            'sellToken': sell, 'buyToken': buy, **amounts, 'slippageBps': 50,
            'verification': 'FAST', 'constraints': {'maxHops': 1}}


def quote_grid_wave_request(request, wave):
    if wave is None:
        return request
    # Both estimate and bound identities include the limit. Never wrap it or
    # change the mints, specified amount or the native payer/recipient pair.
    require(type(wave) is int and 0 <= wave < 10000, 'grid-wave-range')
    return dict(request, slippageBps=wave)


def check_grid_estimate(request, quote, reference, pool, protocol, program, a_to_b, native):
    from bank_grid_parity import amounts

    require(native['controlled_net_recipient_verified'] is True, 'grid-native-execution-failed')
    swap = native['cases'][1]
    exact_out = request['kind'] == 'EXACT_OUT'
    amount_in = str(swap['required_input_raw']) if exact_out else request['sellAmount']
    amount_out = str(swap['net_recipient_raw_delta'])
    require(quote.get('estimateOnly') is True and 'quoteId' not in quote
            and quote['snapshotRef'] == reference
            and all(quote[key] == request[key] for key in ('chainKey', 'kind', 'sellToken', 'buyToken'))
            and quote['verification'] == {'level': 'INDICATIVE', 'success': False, 'reason': 'AMOUNT_ESTIMATE'}
            and len(quote['routes']) == 1, 'grid-estimate-binding')
    route = quote['routes'][0]
    path = route if exact_out else route['path']
    expected_edge = {'pool_id': pool['pool'], 'protocol': protocol, 'zero_for_one': a_to_b, 'to': request['buyToken']}
    require(path['tokens'] == [request['sellToken'], request['buyToken']]
            and path['edges'] == [expected_edge] and path['edges'][0]['zero_for_one'] is a_to_b,
            'grid-estimate-path')
    try:
        actual = amounts(request, quote, route, path, planned=False)
    except (ValueError, KeyError, TypeError, IndexError) as error:
        raise VerificationError(f'grid-estimate-settlement:{error}') from error
    require(actual == [amount_in, amount_out], 'grid-native-amount-mismatch')
    if exact_out:
        require(route.get('factory') == program, 'grid-exact-out-program')
        return {'native_amount_in': swap['required_input_raw']}
    return {'native_amount_out': swap['net_recipient_raw_delta']}


def quote_grid_rows(fixture, baseline, forward, catalog, *, status, bound_grid, recorded=None, router_url=None,
                    token=None, profile='solana', quote_http=None, forward_elapsed_ns=None, prior_quotes=None,
                    startup_native=None, exact_out_first=False, wave=None):
    """Use a fixed request inventory for both normal HTTP and retained-body replay."""
    if wave is not None:
        require(startup_native is not None, 'grid-wave-scope')
    if startup_native is not None:
        require(recorded is None and profile == 'solana_joint' and bound_grid, 'grid-startup-native-scope')
    pool = fixture.manifest['pool']
    reference = baseline['reference']
    view = canonical_json_digest(reference)
    require(status['quote_view_id'] == view and type(status['graph_version']) is int
            and status['graph_version'] > 0, 'grid-router-view')
    require(reference['block'] == {'chain_key': CHAIN, 'number_or_slot': fixture.slot,
            'hash': fixture.block['blockhash'], 'parent_hash': fixture.block['previousBlockhash'],
            'timestamp_ms': fixture.block['blockTime'] * 1000}, 'grid-fixed-block')
    protocol = SPECS[fixture.label][1]
    require(len(baseline['pools']) == 1 and baseline['pools'][0]['protocol'] == protocol
            and baseline['pools'][0]['pool_id'] == pool['pool']
            and baseline['pools'][0]['token0'] == pool['mint_a']
            and baseline['pools'][0]['token1'] == pool['mint_b'], 'grid-baseline-pool')
    adapter = protocol + '@' + baseline['pools'][0]['adapter_version']
    protocol_view = None
    rows = {}
    endpoints = ((False, 'address_free_quotes', '/v1/quote'),
                 (True, 'address_free_exact_out_quotes', '/v1/quote-exact-out'))
    for exact_out, key, endpoint in (reversed(endpoints) if exact_out_first else endpoints):
        rows[key] = []
        if recorded is not None:
            require(isinstance(recorded[key], list) and len(recorded[key]) == 2, 'grid-direction-count')
        for index, a_to_b in enumerate((True, False)):
            native_request = quote_grid_request(pool, a_to_b, exact_out)
            request = quote_grid_wave_request(native_request, wave)
            if recorded is None:
                row = {'request': request, 'response': (quote_http or read_http)(
                    router_url + endpoint, token, request, timeout=15)}
            else:
                row = recorded[key][index]
                require(canonical_json_digest(row['request']) == canonical_json_digest(request)
                        and ('bound' in row) is bound_grid, 'grid-request-substitution')
            quote = recorded_http_body(row['response'])
            require(quote.get('quoteViewId') == view and type(quote.get('graphVersion')) is int
                    and quote['graphVersion'] == status['graph_version'], 'grid-estimate-view')
            bindings = quote.get('protocolViewIds')
            require(isinstance(bindings, dict) and set(bindings) == {adapter}
                    and isinstance(bindings[adapter], str) and re.fullmatch('[0-9a-f]{64}', bindings[adapter])
                    and protocol_view in (None, bindings[adapter]), 'grid-protocol-view')
            protocol_view = bindings[adapter]
            # verify_saved_execution has already re-executed the forward ExactIn.
            if a_to_b and not exact_out:
                native, elapsed = forward, forward_elapsed_ns
            elif startup_native is not None:
                # The native oracle checks raw amounts. The HTTP quote's
                # actual slippage limit is checked separately by check_bound_cell.
                native, elapsed = startup_native(fixture, catalog, native_request)
            else:
                start = time.monotonic_ns()
                native = run_native(fixture.manifest, amount=1000000, a_to_b=a_to_b,
                                    exact_out=15000 if exact_out else None, catalog=catalog)
                elapsed = time.monotonic_ns() - start
            if startup_native is not None:
                row['native_startup_elapsed_ns'] = elapsed
            elif recorded is None and forward_elapsed_ns is not None:
                row['native_elapsed_ns'] = elapsed
            expected = check_grid_estimate(request, quote, reference, pool, protocol,
                                           fixture.manifest['catalog_row']['address'], a_to_b, native)
            if recorded is not None:
                require(all(type(row.get(k)) is int and row[k] == v for k, v in expected.items()),
                        'grid-native-result-substitution')
            else:
                row.update(expected)
            if bound_grid:
                from solana_bound_grid import check_bound_cell
                if recorded is None:
                    row['bound'] = check_bound_cell(fixture, native, request, quote, router_url=router_url,
                                                    token=token, profile=profile, quote_http=quote_http,
                                                    prior_quotes=prior_quotes)
                else:
                    require(isinstance(row['bound'], dict), 'grid-bound-cell-missing')
                    check_bound_cell(fixture, native, request, quote, recorded=row['bound'], profile=profile,
                                     prior_quotes=prior_quotes)
            rows[key].append(row)
    return rows


def run_case(label,output,parser_bin,router_bin,timeout=45,*,clmm_window='full-captured',bank_directory=BANK_DIRECTORY,catalog=CATALOG,quote_only=False,bound_grid=False):
    require(not output.exists(),'process-case-output-exists');output.mkdir(parents=True)
    fixture=FixedBankRPC(label,clmm_window=clmm_window,bank_directory=bank_directory,catalog=catalog)
    native_path=bank_directory/(label+'-native-execution.json')
    native=json.loads(native_path.read_text())
    native_check=verify_saved_execution(fixture.manifest,native,catalog=catalog)
    result={'schema_version':3,'tick_window':tick_window_declaration(fixture),'case':label,'authority':'fixed public accounts/Clock/blockhash served read-only to normal Rust parser and normal router over existing http-development journal','sourcebank':str(fixture.sourcebank.relative_to(ROOT)),'sourcebank_sha256':digest(fixture.sourcebank.read_bytes()),'sourcebank_slot':fixture.slot,'clock':fixture.clock,'block':fixture.block,'token_identity':fixture.token_identity(),'native_replay':native_check,'historical_original_bank_verified':False,'current_mainnet_freshness_claimed':False,'normal_process_quote_observed':False,'r01_pool_gross_verified':False,'selected_plan_recipient_token_delta_verified':False,'production_router_instruction_execution_verified':False}
    server=fixture.serve();processes=[];streams=[]
    try:
        token=secrets.token_urlsafe(32);parser_port=free_port();router_port=free_port();configs=make_configs(fixture,output,f'http://127.0.0.1:{server.server_port}',parser_port,router_port,token)
        result['freshness_policy']={'startup_max_baseline_age_ms':FRESHNESS,'router_max_state_age_ms':FRESHNESS,'Clock_rewritten':False,'scope':'explicit offline test configuration'}
        commands={};result['binaries']={}
        for alias,source in [('parser',parser_bin),('router',router_bin)]:
            # Cases in this run record and verify the same content-addressed executables.
            binary,pin=pin_binary(source,output.parent/'binaries');result['binaries'][alias]=pin
            cfg_path=output/(alias+'-config.json');cfg_path.write_text(json.dumps(configs[alias],indent=2)+'\n');cfg_path.chmod(0o600)
            command=[str(binary),'--config',str(cfg_path)];commands[alias]=command
            stream=(output/(alias+'.log')).open('w');streams.append(stream)
            processes.append(subprocess.Popen(command,cwd=ROOT/('chain-parser-rust' if alias=='parser' else 'dex-router'),stdout=stream,stderr=subprocess.STDOUT))
        result['commands']=commands
        parser_url=f'http://127.0.0.1:{parser_port}';router_url=f'http://127.0.0.1:{router_port}';deadline=time.monotonic()+timeout;last={}
        while time.monotonic()<deadline:
            baseline=read_http(parser_url+'/internal/chains/'+CHAIN+'/baseline',token)
            last['parser_baseline']=baseline
            if baseline.get('http_status')==200:
                body=baseline['body'];block=body.get('reference',{}).get('block',{})
                require(block.get('number_or_slot')==fixture.slot and block.get('hash')==fixture.block['blockhash'],'normal-parser-fixed-bank-binding')
                result['parser_baseline_observed']=True
                replica=read_http(router_url+'/internal/chains/'+CHAIN+'/status',token);last['router_status_before_quote']=replica
                if router_scope_ready(replica,body['reference']):break
            if any(p.poll() is not None for p in processes):break
            # Record a bounded number of actual normal errors before leaving an
            # unsupported deployment rejected. No fabricated positive baseline.
            error_text=(output/'parser.log').read_text(errors='replace')
            if 'TOKEN_PROGRAM_VERSION_UNSUPPORTED' in error_text and len(fixture.trace)>=8:break
            time.sleep(.25)
        result.update(last)
        if last.get('parser_baseline',{}).get('http_status')==200:
            result['window_scope_observation']=observe_window_scope(fixture,last['parser_baseline']['body'])
        if quote_only or label == 'cpmm-legacy':
            result['quote_only'] = True
            result['bound_grid'] = bound_grid
            baseline = recorded_http_body(result['parser_baseline'])
            require(router_scope_ready(result['router_status_before_quote'], baseline['reference']), 'grid-router-not-ready')
            status = recorded_http_body(result['router_status_before_quote'])
            result.update(quote_grid_rows(fixture, baseline, native, catalog, status=status, bound_grid=bound_grid,
                                          router_url=router_url, token=token))
            result.update(normal_process_quote_observed=True, r01_pool_gross_verified=True)
            return result
        p=fixture.manifest['pool'];request={'chainKey':CHAIN,'kind':'EXACT_IN','sellToken':WSOL,'buyToken':p['mint_b'],'sellAmount':'1000000','caller':native['payer'],'recipient':native['recipient'],'slippageBps':50,'verification':'FAST'}
        result['quote_request']=request
        quote=read_http(router_url+'/v1/quote',token,request,timeout=15);result['normal_quote_response']=quote
        if quote.get('http_status')==200:
            q=quote['body'];result['window_scope_observation']=observe_window_scope(fixture,result['parser_baseline']['body'],q);ref=q.get('snapshotRef',{});block=ref.get('block',{})
            require(block.get('number_or_slot')==fixture.slot and block.get('hash')==fixture.block['blockhash'],'normal-quote-fixed-bank-binding')
            require(q.get('quality',{}).get('candidateScope')==[p['pool']],'normal-quote-scope')
            reference_quantities=execution_quantities(fixture.manifest,native)
            comparison=compare_quote(q,reference_quantities);result['comparison']=comparison;result['normal_process_quote_observed']=True
            quote_id=q['quoteId'];evidence=read_http(router_url+'/internal/quotes/'+quote_id+'/evidence',token)
            result['normal_router_plan_evidence']=evidence
            build=read_http(router_url+'/v1/quotes/'+quote_id+'/build',token,{},timeout=15)
            result['normal_router_build_response']=build;result['execution_adapter_trigger']=execution_adapter_trigger()
            require(evidence.get('http_status')==200,'normal-router-cached-plan-unavailable')
            selection=selected_plan_quantities(q,evidence['body'],fixture,native);result['selected_plan_quantities']=selection;result['normal_router_cached_plan_bound']=True
            result['r01_pool_gross_verified']=comparison['r01_pool_gross_verified']
            if build.get('http_status')==200:
                raise VerificationError('production-build-now-succeeded-preserve-instructions-for-direct-execution; test-ABI-fallback-not-authorized-for-this-response')
            projection=replay_selected_quantities(fixture.manifest,selection,catalog=catalog);result['selected_plan_quantity_replay']=projection
            if projection['selected_quantities_native_execution_succeeded']:
                selected=projection['quantities'];received=selected['recipient_token_delta'];expected=reference_quantities['recipient_token_delta']
                comparison['quantities']['recipient_token_delta'].update(router_selected_replay_value=received,verified=received==expected,reason='actual selected amount/minOut projected through existing test ABI and executed against original SBF/token programs')
                result['selected_plan_recipient_token_delta_verified']=received==expected
                comparison['selected_replay_pool_gross']={'quantity_basis':'pool_gross','value':selected['pool_gross'],'reference_value':reference_quantities['pool_gross'],'verified':selected['pool_gross']==reference_quantities['pool_gross']}
            result['after_chain_fees']={'quantity_basis':'after_chain_fees_unavailable','value':q.get('netBuyAmountEstimate'),'reason':q.get('costs',{}).get('unavailableReason'),'compared_with_token_delta':False}
            result['production_router_instruction_execution_verified']=False
        for alias,url in [('parser',parser_url),('router',router_url)]:result[alias+'_status']=read_http(url+'/internal/chains/'+CHAIN+'/status',token)
    except Exception as error:result.update(error_type=type(error).__name__,error=str(error))
    finally:
        for p in processes:
            if p.poll() is None:p.terminate()
        for p in processes:
            try:p.wait(timeout=10)
            except subprocess.TimeoutExpired:p.kill();p.wait()
        for f in streams:f.close()
        server.shutdown();server.server_close()
        result['rpc_trace']=fixture.trace
        result['uncaptured_account_requests']=[r for r in fixture.trace if r['error'] and 'uncaptured-account' in r['error']['message']]
        result['process_exit_codes']=[p.returncode for p in processes]
        result['binary_source_changed_during_case']={alias:digest(Path(record['source']).read_bytes())!=record['sha256'] for alias,record in result.get('binaries',{}).items()}
        if any(result['binary_source_changed_during_case'].values()):result.update(r01_pool_gross_verified=False,selected_plan_recipient_token_delta_verified=False,production_router_instruction_execution_verified=False,error='normal binary changed during case')
        accounts, _, _ = validate_capture(fixture.manifest, catalog=catalog)
        result['original_account_bytes_and_clock_unchanged'] = fixture.accounts == accounts
        for alias in ['parser','router']:
            path=output/(alias+'.log')
            if path.exists():result[alias+'_log_sha256']=digest(path.read_bytes())
        (output/'result.json').write_text(json.dumps(result,indent=2)+'\n')
    return result


def recorded_http_body(record):
    require(record.get('http_status')==200,'recorded-successful-normal-HTTP-required')
    raw=base64.b64decode(record['raw_body_base64'],validate=True)
    require(digest(raw)==record['body_sha256'] and json.loads(raw)==record['body'],'recorded-normal-HTTP-body-integrity')
    return record['body']


def verify_recorded_case(record,*,bank_directory=BANK_DIRECTORY,catalog=CATALOG):
    """Recheck a recorded normal Plan and freshly replay its selected quantities.

    This does not start the Parser/Router again or assert current quote validity.
    Full process reexecution uses run; this command verifies the retained record
    against the unchanged public input and newly executed original native SBF.
    """
    fixture=FixedBankRPC(record['case'],clmm_window=record.get('tick_window',{}).get('requested_clmm_window','full-captured'),bank_directory=bank_directory,catalog=catalog)
    if 'tick_window' in record:require(record['tick_window']==tick_window_declaration(fixture),'recorded-window-declaration-substitution')
    require(record['sourcebank_sha256']==digest(fixture.sourcebank.read_bytes()),'recorded-sourcebank-hash')
    require(record['clock']==fixture.clock and record['block']==fixture.block,'recorded-fixed-bank-substitution')
    require(record.get('original_account_bytes_and_clock_unchanged') is True,'recorded-input-mutation')
    require(not any(record.get('binary_source_changed_during_case',{}).values()),'recorded-binary-changed-during-case')
    for pin in record['binaries'].values():
        archive=Path(pin['archived_identical_bytes']).resolve();require(archive.is_relative_to(ROOT/'integration/artifacts/local'),'recorded-normal-binary-cache-scope')
        require(digest(archive.read_bytes())==pin['sha256'],'recorded-normal-binary-pin')
    quote=recorded_http_body(record['normal_quote_response']);evidence=recorded_http_body(record['normal_router_plan_evidence'])
    window_observation=observe_window_scope(fixture,recorded_http_body(record['parser_baseline']),quote)
    if 'window_scope_observation' in record:require(record['window_scope_observation']==window_observation,'recorded-window-scope-substitution')
    native=json.loads((bank_directory/(fixture.label+'-native-execution.json')).read_text())
    verify_saved_execution(fixture.manifest,native,catalog=catalog)
    reference=execution_quantities(fixture.manifest,native);comparison=compare_quote(quote,reference)
    selection=selected_plan_quantities(quote,evidence,fixture,native)
    projection=replay_selected_quantities(fixture.manifest,selection,catalog=catalog)
    require(projection['selected_quantities_native_execution_succeeded'],'recorded-selected-quantity-native-failure')
    require(projection['execution']==record['selected_plan_quantity_replay']['execution'],'recorded-selected-instruction-or-state-mismatch')
    received=projection['quantities']['recipient_token_delta'];same=received==reference['recipient_token_delta']
    require(comparison['r01_pool_gross_verified'] and same,'recorded-normal-plan-math-or-recipient-difference')
    return {'schema_version':3,'tick_window':tick_window_declaration(fixture),'window_scope_observation':window_observation,'r01_pool_gross_verified':True,'selected_plan_recipient_token_delta_verified':True,'quantities':{'pool_gross':{'quantity_basis':'pool_gross','value':comparison['quantities']['pool_gross']['router_value'],'reference_value':reference['pool_gross']},'recipient_token_delta':{'quantity_basis':'recipient_token_delta','value':received,'reference_value':reference['recipient_token_delta']}},'after_chain_fees':comparison['quantities']['after_chain_fees'],'normal_process_reexecuted':False,'fresh_original_SBF_execution':True,'recorded_plan_replay_only':True,'quote_current_validity_claimed':False,'production_router_instruction_execution_verified':False,'historical_original_bank_verified':False}


def verify_quote_grid(directory, *, bank_directory=BANK_DIRECTORY, catalog=CATALOG, bound_grid=False):
    """Replay all twelve single-pool cells from one retained normal-process run."""
    summary = json.loads((directory / 'summary.json').read_text())
    labels = summary['requested_labels']
    require(sorted(labels) == sorted(DEFAULT_LABELS) and summary['quote_only'] is True
            and summary.get('bound_grid', False) is bound_grid and summary['same_normal_binary_freeze'] is True
            and summary['all_r01_pool_gross_verified'] is True and summary['historical_original_bank_verified'] is False
            and summary['production_router_solana_transaction_adapter_claimed'] is False, 'grid-summary-scope')
    records = [json.loads((directory / label / 'result.json').read_text()) for label in labels]
    require(same_binary_freeze(records), 'grid-normal-binary-freeze')
    cases = [{k: r.get(k) for k in ('case', 'normal_process_quote_observed', 'r01_pool_gross_verified',
                                     'selected_plan_recipient_token_delta_verified',
                                     'production_router_instruction_execution_verified', 'error')} for r in records]
    require(summary['cases'] == cases, 'grid-summary-cases')
    checked = set()
    cells = []
    for label, record in zip(labels, records):
        require(record['case'] == label and record['quote_only'] is True and record.get('bound_grid', False) is bound_grid
                and record['normal_process_quote_observed'] is True and record['r01_pool_gross_verified'] is True
                and record['original_account_bytes_and_clock_unchanged'] is True and not record.get('error')
                and record['production_router_instruction_execution_verified'] is False
                and record['historical_original_bank_verified'] is False
                and record['current_mainnet_freshness_claimed'] is False, 'grid-case-scope')
        for alias, pin in record['binaries'].items():
            binary = Path(pin['archived_identical_bytes']).resolve()
            require(binary.parent == (directory / 'binaries').resolve()
                    and binary.is_relative_to(ROOT / 'integration/artifacts/local')
                    and binary.name == Path(pin['source']).name + '-' + pin['sha256']
                    and record['commands'][alias][0] == pin['source'] == pin['path']
                    and binary.stat().st_size == pin['bytes'], 'grid-binary-provenance')
            if binary not in checked:
                require(digest(binary.read_bytes()) == pin['sha256'], 'grid-binary-digest')
                checked.add(binary)
        fixture = FixedBankRPC(label, clmm_window=summary['clmm_window'], bank_directory=bank_directory, catalog=catalog)
        require(record['sourcebank_sha256'] == digest(fixture.sourcebank.read_bytes())
                and record['sourcebank_slot'] == fixture.slot and record['clock'] == fixture.clock
                and record['block'] == fixture.block and record['token_identity'] == fixture.token_identity()
                and record['tick_window'] == tick_window_declaration(fixture), 'grid-fixed-bank')
        baseline = recorded_http_body(record['parser_baseline'])
        status = recorded_http_body(record['router_status_before_quote'])
        require(router_scope_ready(record['router_status_before_quote'], baseline['reference'])
                and record['window_scope_observation'] == observe_window_scope(fixture, baseline), 'grid-snapshot')
        native = json.loads((bank_directory / (label + '-native-execution.json')).read_text())
        require(record['native_replay'] == verify_saved_execution(fixture.manifest, native, catalog=catalog),
                'grid-saved-execution')
        rows = quote_grid_rows(fixture, baseline, native, catalog, status=status, bound_grid=bound_grid, recorded=record)
        for pair in rows.values():
            for row in pair:
                q = row['response']['body']
                cells.append({'case': label, 'kind': q['kind'], 'slot': fixture.slot, 'hash': fixture.block['blockhash'],
                              'pool': fixture.manifest['pool']['pool'], 'sell': q['sellToken'], 'buy': q['buyToken'],
                              'amount_in': q['routes'][0]['amount_in'], 'amount_out': q['grossBuyAmount'],
                              'estimate_sha256': row['response']['body_sha256']})
                if bound_grid:
                    from solana_bound_grid import replay_bound_settlement
                    bound = row['bound']
                    quote = bound['response']['body']
                    settlement = replay_bound_settlement(fixture, bound)
                    cells[-1].update({k: quote[k] for k in ('quoteId', 'planHash', 'executionBindingHash',
                                                            'searchPolicyHash', 'chainKey', 'quoteViewId')})
                    cells[-1].update(
                        controlled_spl_settlement=settlement,
                        policyVersion=quote['searchPolicyLimits']['policyVersion'],
                        splitEvaluationPolicy=quote['searchPolicyLimits']['splitEvaluationPolicy'],
                        protocol=SPECS[label][1],
                        direction='ZERO_FOR_ONE' if q['sellToken'] == fixture.manifest['pool']['mint_a']
                        else 'ONE_FOR_ZERO',
                        reference_amount_in=str(-int(settlement['accounts']['payer']['delta'])),
                        reference_amount_out=settlement['accounts']['recipient']['delta'],
                        evidence_body_sha256=bound['evidence']['body_sha256'])
    if bound_grid:
        require(len({cell['searchPolicyHash'] for cell in cells}) == 1, 'grid-mixed-search-policies')
    return {'scope': 'FIXED_PUBLIC_ACCOUNTS_CONTROLLED_SBF', 'cells': cells, 'matched_cells': len(cells),
            'controlled_spl_settlement_cells': sum('controlled_spl_settlement' in cell for cell in cells),
            'bound_cells': len(cells) if bound_grid else 0, 'fresh_original_SBF_execution': True,
            'binaries': {alias: pin['sha256'] for alias, pin in records[0]['binaries'].items()},
            'normal_process_reexecuted': False, 'historical_original_bank_verified': False,
            'production_router_instruction_execution_verified': False, 'current_mainnet_freshness_claimed': False}


def same_binary_freeze(records):
    if not records:return False
    fingerprints=[]
    for record in records:
        bins=record.get('binaries',{});changed=record.get('binary_source_changed_during_case',{})
        if set(bins)!={'parser','router'} or set(changed)!={'parser','router'} or any(value is not False for value in changed.values()):return False
        pair=tuple(bins[alias].get('sha256') for alias in ('parser','router'))
        if not all(isinstance(value,str) and re.fullmatch(r'[0-9a-f]{64}',value) for value in pair):return False
        fingerprints.append(pair)
    return len(set(fingerprints))==1


def live_pool_configs(fixtures, endpoint, *, cross_dex=False, advanced_clmm=False):
    pools = [pool_config(fixture) for fixture in fixtures]
    if cross_dex:
        # This Raydium CPMM pool connects USDT to the WSOL/USDC pool.
        pools[0].update(id='AddZXoGEs6pR6bgp51vjNasKN8jFnizsu6j5P3PSphqk',
                        token1='Es9vMFrzaCERmJfrF4H2FYD4KCoNkY11McCe8BenwNYB')
    read = rpc_read(endpoint, 'getMultipleAccounts', [
        [pool['id'] for pool in pools], {'encoding': 'base64', 'commitment': 'finalized'},
    ])
    accounts = read['response']['result']['value']
    require(len(accounts) == len(pools), 'live-pool-discovery-count')
    for fixture, pool, account in zip(fixtures, pools, accounts):
        require(account is not None and account['owner'] == pool['program_id'], 'live-pool-program-owner')
        row = fixture.manifest['catalog_row']
        current = parse_pool(row['protocol'], pool['id'], account)
        require((current['mint_a'], current['mint_b']) == (pool['token0'], pool['token1']),
                'live-pool-mint-drift')
        if cross_dex and fixture.label == 'cpmm':
            pool['accounts'] = [pool['id'], current['vault_a'], current['vault_b'],
                                current['config'], current['mint_a'], current['mint_b']]
            config_read = rpc_read(endpoint, 'getMultipleAccounts', [
                [current['config']], {'encoding': 'base64', 'commitment': 'finalized'},
            ])
            config = config_read['response']['result']['value'][0]
            require(config is not None and config['owner'] == pool['program_id'], 'live-pool-config-owner')
            pool['fee_numerator'] = int.from_bytes(account_bytes(config)[12:20], 'little')
        if fixture.label != 'cpmm':
            span = (60 if fixture.label == 'clmm' else 88) * current['tick_spacing']
            require(span > 0, 'live-pool-tick-spacing')
            center = current['tick_current'] // span * span
            if advanced_clmm and fixture.label == 'clmm':
                pool['protocol'] = 'raydium-clmm-advanced'
            radius = 1 if fixture.label == 'clmm' and not advanced_clmm else 3
            pool[SPECS[fixture.label][2]]['tick_array_starts'] = [
                center + offset * span for offset in range(-radius, radius + 1)
            ]
    return pools


def live_quote_requests(sell, buy, hops):
    common = {'chainKey': CHAIN, 'sellToken': sell, 'buyToken': buy,
              'slippageBps': 50, 'verification': 'FAST', 'constraints': {'maxHops': hops}}
    return (
        ('/v1/quote', dict(common, kind='EXACT_IN', sellAmount='1000000')),
        ('/v1/quote-exact-out', dict(common, kind='EXACT_OUT', buyAmount='15000', maxSellAmount='1000000')),
    )


def live_scope_quotes(router_url, token, snapshot, pools, *, cross_dex=False, on_first_quote=None,
                      expected_history_gaps=None):
    ids = {pool['id'] for pool in pools}
    mint_a, mint_b = pools[0]['token0'], pools[0]['token1']
    hops = 1
    forward_paths = [[pool['id']] for pool in pools]
    if cross_dex:
        onward_mint = pools[1]['token1']
        require(len({mint_a, mint_b, onward_mint}) == 3
                and all({pool['token0'], pool['token1']} == {mint_a, onward_mint} for pool in pools[1:]),
                'live-cross-dex-token-pair')
        mint_a, mint_b = mint_b, onward_mint
        hops = 2
        forward_paths = [[pools[0]['id'], pool['id']] for pool in pools[1:]]
    else:
        require(all({pool['token0'], pool['token1']} == {mint_a, mint_b} for pool in pools),
                'live-pool-token-pair-drift')
    results = []
    for sell, buy in ((mint_a, mint_b), (mint_b, mint_a)):
        requests = live_quote_requests(sell, buy, hops)
        quotes = []
        for path, request in requests:
            response = read_http(router_url + path, token, request, timeout=15)
            require(response['http_status'] == 200,
                    f'live-solana-quote-rejected:{request["kind"]}:{sell}:'
                    f'{response["http_status"]}:{str(response.get("body", response.get("error")))[:300]}')
            if on_first_quote is not None:
                on_first_quote()
                on_first_quote = None
            quotes.append(response['body'])
        q_in, q_out = quotes
        require(all(q['estimateOnly'] and q['snapshotRef'] == snapshot for q in (q_in, q_out)),
                'live-quote-snapshot-or-mode')
        if expected_history_gaps is not None:
            require(all(q['quality'].get('historyIndependent') is True
                        and q['quality'].get('historyGaps') == expected_history_gaps
                        for q in (q_in, q_out)), 'live-quote-history-gaps')
        require(all(set(q['quality'].get('candidatePoolIds', [])) == ids for q in (q_in, q_out)),
                'live-quote-candidate-scope')
        in_paths = [[edge['pool_id'] for edge in route['path']['edges']] for route in q_in['routes']]
        out_paths = [[edge['pool_id'] for edge in route['edges']] for route in q_out['routes']]
        paths = forward_paths if sell == mint_a else [list(reversed(path)) for path in forward_paths]
        require(len(in_paths) == len(out_paths) == 1
                and all(path in paths for path in in_paths + out_paths), 'live-quote-pool-path')
        require(q_in['consumedIn'] == '1000000' and q_in['refund'] == '0'
                and decimal_amount(q_in['grossBuyAmount'], 'live-output') > 0
                and q_out['buyAmount'] == '15000'
                and 0 < decimal_amount(q_out['requiredSellAmount'], 'live-input') <= 1000000,
                'live-quote-amounts')
        result = {'sell': sell, 'buy': buy, 'exact_in_output': q_in['grossBuyAmount'],
                  'exact_in_pools': in_paths[0], 'exact_out_input': q_out['requiredSellAmount'],
                  'exact_out_pools': out_paths[0]}
        if cross_dex:
            for path, request in live_quote_requests(sell, buy, 1):
                limited = read_http(router_url + path, token, request, timeout=15)
                require(limited['http_status'] == 404 and limited['body']['error'] == 'NO_ROUTE',
                        'live-cross-dex-one-hop-limit')
        results.append(result)
    return results


def live_block_witness(snapshot, endpoint):
    block = snapshot['block']
    slot = block['number_or_slot']
    record = read_witness_record(endpoint, 'getBlock', [slot, {
        'encoding': 'json', 'transactionDetails': 'none', 'rewards': False,
        'commitment': 'finalized', 'maxSupportedTransactionVersion': 0,
    }])
    witness = sourcebank_block(record, slot)
    require(witness['blockhash'] == block['hash'] and witness['previousBlockhash'] == block['parent_hash']
            and witness['blockTime'] * 1000 == block['timestamp_ms'], 'live-block-witness-mismatch')
    return {'slot': slot, 'hash': witness['blockhash'], 'parent_slot': witness['parentSlot']}


@contextmanager
def live_rpc_switch(endpoint, enabled):
    rejected = threading.Event()
    methods = {'getGenesisHash', 'getMultipleAccounts', 'getBlock', 'getSlot',
               'getBlocks', 'getBlocksWithLimit', 'getFirstAvailableBlock'}
    response_limit = 64 * 1024 * 1024

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_POST(self):
            if not enabled.is_set():
                rejected.set()
                self.send_error(503)
                return
            try:
                length = int(self.headers.get('Content-Length', '0'))
                if not 0 < length <= 65536:
                    self.send_error(400)
                    return
                body = self.rfile.read(length)
                request = json.loads(body)
                if not isinstance(request, dict) or request.get('method') not in methods:
                    self.send_error(400)
                    return
            except (ValueError, TypeError):
                self.send_error(400)
                return
            headers = {'Content-Type': 'application/json',
                       'Accept-Encoding': self.headers.get('Accept-Encoding', 'identity')}
            try:
                with urllib.request.urlopen(urllib.request.Request(endpoint, data=body, headers=headers),
                                            timeout=25) as response:
                    payload = response.read(response_limit + 1)
                    encoding = response.headers.get('Content-Encoding')
            except urllib.error.HTTPError as error:
                retry_after = error.headers.get('Retry-After') if error.headers is not None else None
                error.close()
                self.send_response(error.code)
                if retry_after is not None and '\r' not in retry_after and '\n' not in retry_after:
                    self.send_header('Retry-After', retry_after)
                self.send_header('Content-Length', '0')
                self.end_headers()
                return
            except (OSError, HTTPException):
                self.send_error(502)
                return
            if len(payload) > response_limit:
                self.send_error(502)
                return
            self.send_response(200)
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(payload)))
            if encoding:
                self.send_header('Content-Encoding', encoding)
            self.end_headers()
            try:
                self.wfile.write(payload)
            except (BrokenPipeError, ConnectionResetError):
                pass

    with ThreadingHTTPServer(('127.0.0.1', 0), Handler) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield f'http://127.0.0.1:{server.server_port}', rejected
        finally:
            server.shutdown()
            thread.join()


def replay_live_source_wal(binary, config, publications):
    """Match each observed publication to its acknowledged raw baseline read."""
    command = [str(binary), '--replay-rpc', '--config', str(config), '--chain', CHAIN]
    requested = None
    verified = []
    for published, expected_source in reversed(publications):
        expected_block = published['reference']['block']
        while True:
            require(requested is None or requested > 0, 'live-rpc-source-replay-missing-publication')
            args = command if requested is None else [*command, '--read', str(requested)]
            result = subprocess.run(args, capture_output=True, text=True, timeout=90)
            require(result.returncode == 0, f'live-rpc-source-replay-failed: {result.stderr[-300:]}')
            evidence = json.loads(result.stdout)
            number = evidence['read_number']
            require(evidence['scope'] == 'offline-rpc-baseline-read' and evidence['evidence_only'] is True
                    and type(number) is int and number > 0 and (requested is None or number == requested),
                    'live-rpc-source-replay-receipt')
            requested = number - 1
            snapshot = evidence['snapshot']
            block = snapshot['reference']['block']
            if block['number_or_slot'] <= expected_block['number_or_slot']:
                break
        require(block == expected_block, 'live-rpc-source-replay-block')
        pool_order = lambda pool: pool['pool_id']
        require(sorted(snapshot['pools'], key=pool_order) == sorted(published['pools'], key=pool_order),
                'live-rpc-source-replay-pools')
        read = evidence['read']
        if expected_source is not None:
            require(read['source_id'] == hashlib.sha256(expected_source.encode()).hexdigest(),
                    'live-rpc-source-replay-provider')
        verified.append({'block': block, 'read_number': number, 'session_id': read['session_id'],
                         'source_id': read['source_id'], 'snapshot_sha256': read['snapshot_sha256']})
    return list(reversed(verified))


def verified_history_sources(source_urls, pages):
    summaries = {}
    for index, url in enumerate(dict.fromkeys(source_urls)):
        fingerprint = digest(json.dumps(['public-solana-rpc-history-v1', url], ensure_ascii=False,
                                        separators=(',', ':')).encode())
        summaries[fingerprint] = {
            'configured_index': index, 'rpc_source_fingerprint': fingerprint,
            'pages': 0, 'covered_slots': 0, 'produced_slots': 0, 'transactions': 0,
        }
    for page in pages:
        source = summaries.get(page['rpc_source_fingerprint'])
        require(source is not None, 'live-history-archive-provider')
        source['pages'] += 1
        source['covered_slots'] += page['to'] - page['from'] + 1
        source['produced_slots'] += len(page['produced'])
        source['transactions'] += sum(block['transactions'] for block in page['produced'])
    return list(summaries.values())


def history_capacity(start, end, verified_pages, start_slot, seconds, continuously_backlogged):
    if start is None:
        return {'passed': False, 'requested_seconds': seconds, 'reason': 'NO_BACKLOG_WINDOW'}
    start_time, start_head, start_frontier = start
    end_time, end_head, end_frontier = end
    elapsed = end_time - start_time
    head_advance = end_head - start_head
    committed = end_frontier - start_frontier
    verified_frontier = verified_pages[-1]['to'] + 1 if verified_pages else start_slot
    verified = max(0, verified_frontier - start_frontier)
    remaining = end_head - end_frontier
    net = verified - head_advance
    if elapsed < seconds:
        reason = 'WINDOW_INCOMPLETE'
    elif not continuously_backlogged:
        reason = 'BACKLOG_NOT_CONTINUOUS'
    elif head_advance <= 0:
        reason = 'FINALIZED_HEAD_DID_NOT_ADVANCE'
    elif committed <= head_advance:
        reason = 'COMMITTED_RATE_NOT_ABOVE_HEAD'
    elif net <= 0:
        reason = 'VERIFIED_RATE_NOT_ABOVE_HEAD'
    else:
        reason = None
    return {'passed': reason is None, 'reason': reason, 'requested_seconds': seconds,
            'elapsed_seconds': round(elapsed, 3), 'head_slots_advanced': head_advance,
            'committed_contiguous_slots': committed, 'verified_contiguous_slots': verified,
            'initial_backlog_slots': start_head - start_frontier, 'remaining_backlog_slots': remaining,
            'head_slots_per_second': round(head_advance / elapsed, 3) if elapsed else None,
            'committed_slots_per_second': round(committed / elapsed, 3) if elapsed else None,
            'verified_slots_per_second': round(verified / elapsed, 3) if elapsed else None,
            'estimated_remaining_seconds': round(remaining * elapsed / net, 3) if reason is None else None}


def capacity_binary(path):
    def identity(stat):
        return stat.st_dev, stat.st_ino, stat.st_size, stat.st_mtime_ns, stat.st_ctime_ns

    path = Path(path)
    with path.open('rb') as binary:
        before = os.fstat(binary.fileno())
        sha256 = hashlib.file_digest(binary, 'sha256').hexdigest()
        after = os.fstat(binary.fileno())
    require(identity(before) == identity(after) == identity(path.stat()),
            'live-history-capacity-binary-changed-during-hash')
    return {'sha256': sha256, 'bytes': after.st_size}


def process_cpu_seconds(raw):
    days, sep, clock = raw.rpartition('-')
    fields = clock.split(':')
    if len(fields) not in (2, 3) or not all(part.isdigit() for part in fields[:-1]):
        raise ValueError('invalid process CPU time')
    if not re.fullmatch(r'[0-9]+(?:\.[0-9]+)?', fields[-1]) or (sep and not days.isdigit()):
        raise ValueError('invalid process CPU time')
    early = sum(int(part) * 60**i for i, part in enumerate(reversed(fields[:-1]), start=1))
    return (int(days) * 86400 if sep else 0) + early + float(fields[-1])


def sample_capacity_processes(children):
    by_pid = {child.pid: alias for alias, child in children.items()}
    try:
        sampled = subprocess.run(
            ['ps', '-o', 'pid=', '-o', 'time=', '-o', 'rss=', '-p', ','.join(map(str, by_pid))],
            timeout=1, capture_output=True, text=True,
        )
    except (OSError, subprocess.TimeoutExpired):
        return {}
    processes = {}
    for line in sampled.stdout.splitlines():
        try:
            pid, cpu, rss = line.split()
            alias = by_pid[int(pid)]
            processes[alias] = {'cpu_seconds': process_cpu_seconds(cpu), 'rss_bytes': int(rss) * 1024}
        except (ValueError, KeyError):
            continue
    return processes


def capacity_resources(samples):
    result = {'logical_cpus': os.cpu_count(), 'samples': len(samples), 'processes': {}}
    for alias in ('parser', 'router'):
        present = [sample[alias] for _, sample in samples if alias in sample]
        peak_rss = max((row['rss_bytes'] for row in present), default=None)
        cpu = elapsed = None
        if len(samples) >= 2 and alias in samples[0][1] and alias in samples[-1][1]:
            elapsed = samples[-1][0] - samples[0][0]
            cpu = samples[-1][1][alias]['cpu_seconds'] - samples[0][1][alias]['cpu_seconds']
        if elapsed is None or elapsed <= 0 or cpu < 0:
            cpu = elapsed = None
        result['processes'][alias] = {
            'samples': len(present), 'max_sampled_rss_bytes': peak_rss,
            'cpu_seconds': round(cpu, 3) if cpu is not None else None,
            'mean_cpu_cores': round(cpu / elapsed, 3) if elapsed else None,
        }
    return result


def verify_outage_backfill_quotes(before, after):
    old, new = before['snapshot'], after['snapshot']
    require(all(new[key] >= old[key] for key in ('online_generation', 'journal_seq')),
            'live-outage-backfill-online-regression')
    if new == old:
        require(before['quotes'] == after['quotes'], 'live-outage-backfill-changed-same-snapshot-quotes')


def live_history_read(url, token, *, allow_missing=False, body=None):
    deadline = time.monotonic() + 10
    while True:
        response = read_http(url, token, body)
        result = response.get('body') or {}
        busy_status = result.get('queue') is None and result.get('runtime_error') == 'HISTORY_OWNER_BUSY'
        if result.get('error') != 'HISTORY_OWNER_BUSY' and not busy_status:
            if allow_missing and response['http_status'] == 404 and result.get('error') == 'HISTORY_ARCHIVE_NOT_FOUND':
                return None
            require(response['http_status'] == 200, f'live-history-read:{result.get("error")}')
            return result
        if busy_status and response['http_status'] == 200:
            # The command ran. Wait for the status read without applying it again.
            body = None
        require(time.monotonic() < deadline, 'live-history-owner-busy-deadline')
        time.sleep(0.1)


def observe_live_history(parser_url, token, initial, qualified, archive_root, archive_url,
                         minimum_pages, witness_endpoint, capacity_seconds=None, *,
                         capacity_backlog_slots=None, sample_processes=None, outage_gap=None,
                         transaction_metadata=False):
    path = f'{parser_url}/internal/chains/{CHAIN}'

    def status(*, pause=None):
        body = None if pause is None else {'paused': pause}
        runtime = live_history_read(path + '/history-status', token, body=body)
        queue = runtime['queue']
        require(queue is not None and runtime['archive_enabled'] and queue['enabled'] and queue['history_independent']
                and queue['historical_accounts_complete'] is False,
                f'live-history-queue-ineligible:{runtime["runtime_error"]}')
        if pause is not None:
            require(queue['paused'] is pause, 'live-history-worker-pause-mismatch')
        return runtime, queue

    def receipt_for(queue, first, last):
        suffix = f'{queue["dataset_hash"]}/{queue["canonical_revision"]}/{first}/{last}'
        return live_history_read(f'{path}/history-archive/{suffix}', token, allow_missing=True)

    def receipt_prefix(queue, frontier, maximum):
        prefix = archive_prefix(archive_root, queue, start, min(maximum, queue['archived_records']))
        count = 0
        receipt_frontier = start
        for _, _, manifest in prefix:
            if manifest['to'] >= frontier or receipt_for(queue, manifest['from'], manifest['to']) is None:
                break
            count += 1
            receipt_frontier = manifest['to'] + 1
        return count, receipt_frontier

    initial_ref = initial['snapshot']
    start = initial_ref['block']['number_or_slot']
    runtime, opening = status()
    opening_head = opening['head']['slot']
    require(not opening['revoked'] and opening['records'] == 0 and opening_head >= start
            and opening['dataset']['genesis_hash'] == GENESIS, 'live-history-opening-anchor')
    if outage_gap is not None:
        require(opening['paused'] and runtime['max_worker_share'] > 0,
                'live-outage-backfill-opening')
    if outage_gap is not None or opening_head > start:
        required_start = start if outage_gap is None else outage_gap['from']
        pending = [job for job in opening['jobs'] if job['next'] is not None]
        require(any(job['next'] <= required_start <= job['to'] for job in pending),
                'live-history-backfill-missing-start')
        start = min(job['next'] for job in pending)
    started = time.monotonic()
    if capacity_backlog_slots is not None:
        status(pause=True)
    elif outage_gap is not None:
        status(pause=False)
    during = qualified(after=initial_ref)
    require(during['snapshot']['writer_epoch'] == initial_ref['writer_epoch']
            and during['snapshot']['canonical_epoch'] == initial_ref['canonical_epoch'],
            'live-history-online-fence')
    if outage_gap is not None:
        verify_outage_backfill_quotes(initial, during)
    observations = []
    resource_samples = []
    deadline = started + (300 if capacity_backlog_slots is not None else 180)
    capacity_start = None
    continuously_backlogged = True
    previous_head = opening_head
    while True:
        runtime, queue = status()
        require(queue['dataset_hash'] == opening['dataset_hash']
                and queue['canonical_revision'] == opening['canonical_revision'], 'live-history-queue-fence')
        head = queue['head']['slot']
        cursors = [job['next'] for job in queue['jobs'] if job['next'] is not None]
        next_slot = min(cursors, default=head)
        ranges = queue['covered_ranges']
        frontier = ranges[0]['to'] + 1 if ranges and ranges[0]['from'] == start else start
        covered = sum(row['to'] - row['from'] + 1 for row in ranges)
        elapsed = time.monotonic() - started
        capacity_end = (elapsed, head, frontier)
        if capacity_seconds is not None:
            if (capacity_start is None and not queue['revoked'] and started + elapsed < deadline
                    and head - frontier >= (capacity_backlog_slots or 1) and covered == frontier - start):
                if capacity_backlog_slots is not None:
                    status(pause=False)
                capacity_start = capacity_end
                deadline = started + elapsed + capacity_seconds
            elif capacity_start is not None:
                # Even if the head advanced after this interval's commits,
                # the previous head still left work ahead of the new prefix.
                continuously_backlogged &= frontier < previous_head
            previous_head = head
            if capacity_start is not None and sample_processes is not None:
                resource_samples.append((elapsed, sample_processes()))
        if capacity_seconds is None:
            maximum = minimum_pages if outage_gap is None else queue['archived_records']
            archived_prefix, archive_frontier = receipt_prefix(queue, frontier, maximum)
            complete = archived_prefix >= minimum_pages and (
                outage_gap is None or archive_frontier > outage_gap['from'])
        elif queue['revoked'] or started + elapsed >= deadline:
            # Only use pages within the frontier sampled for the rate calculation.
            archived_prefix, _ = receipt_prefix(queue, frontier, queue['archived_records'])
            complete = False
        else:
            archived_prefix = None
            complete = False
        sample = {'head': head, 'next_slot': next_slot, 'pages': queue['records'],
                  'next_contiguous_slot': frontier,
                  'archived_pages': queue['archived_records'], 'source_status': queue['source_status'],
                  'archived_prefix_pages': archived_prefix,
                  'running_pages': sum(job.get('phase') == 'Running' for job in queue['jobs']),
                  'replay_parallel_pages': runtime.get('replay_parallel_pages'),
                  'shared_closing_head_reads': runtime.get('shared_closing_head_reads'),
                  'last_work_ms': runtime.get('last_work_ms'),
                  'last_turn_elapsed_ms': runtime.get('last_turn_elapsed_ms'),
                  'cooldown_ms': runtime.get('cooldown_ms'),
                  'online_revoked': queue['revoked'],
                  'last_error': queue['last_error'], 'archive_error': runtime['archive_error']}
        if not observations or sample != {k: observations[-1][k] for k in sample}:
            observations.append(dict(sample, elapsed_seconds=round(elapsed, 3)))
        if queue['revoked'] or complete or started + elapsed >= deadline:
            break
        time.sleep(1)
    if capacity_backlog_slots is not None and capacity_start is None and not queue['revoked']:
        status(pause=False)
    later = None
    quote_error = 'live-history-online-revoked' if queue['revoked'] else None
    if quote_error is None:
        try:
            later = qualified()
        except VerificationError as error:
            quote_error = str(error)
        if later is not None:
            require(later['snapshot']['block']['number_or_slot'] >= during['snapshot']['block']['number_or_slot']
                    and later['snapshot']['writer_epoch'] == initial_ref['writer_epoch']
                    and later['snapshot']['canonical_epoch'] == initial_ref['canonical_epoch'],
                    'live-history-online-fence')
            if outage_gap is not None:
                verify_outage_backfill_quotes(during, later)

    prefix_slots = frontier - start
    pages = []
    if archived_prefix:
        pages = verify_archived_pages(archive_root, archive_url, lambda a, b: receipt_for(queue, a, b),
                                      queue, start, archived_prefix, witness_endpoint,
                                      transaction_metadata=transaction_metadata)
    require(head > start and 0 <= prefix_slots <= covered <= head - start
            and (not pages or pages[-1]['to'] < next_slot and pages[-1]['to'] < start + prefix_slots),
            'live-history-receipts-outside-covered-prefix')
    capacity = None if capacity_seconds is None else history_capacity(
        capacity_start, capacity_end, pages, start, capacity_seconds, continuously_backlogged,
    )
    if capacity_backlog_slots is not None:
        capacity['requested_initial_backlog_slots'] = capacity_backlog_slots
    if capacity is not None and sample_processes is not None:
        capacity['resources'] = capacity_resources(resource_samples)
    outage_pages = [page for page in pages if outage_gap is not None
                    and page['from'] <= outage_gap['to'] and outage_gap['from'] <= page['to']]
    outage_slots = sum(min(page['to'], outage_gap['to']) - max(page['from'], outage_gap['from']) + 1
                       for page in outage_pages)
    return later or during, {'passed': (archived_prefix >= minimum_pages and quote_error is None
                                      and (capacity is None or capacity['passed'])
                                      and (outage_gap is None or bool(outage_pages))),
                   'requested_pages': minimum_pages, 'quote_error': quote_error,
                   'parallel_pages': runtime.get('parallel_pages', 1),
                   'dedicated_rpc_pacing': runtime.get('solana_dedicated_rpc_pacing', False),
                   'rpc_read_timeout_ms': runtime.get('rpc_read_timeout_ms'),
                   'archive_max_bytes': queue.get('limits', {}).get('max_history_bytes'),
                   'from': start, 'finalized_head': head, 'next_slot': next_slot,
                   'missing_slots': head - start - covered, 'covered_slots': covered,
                   'prefix_slots': prefix_slots,
                   'elapsed_seconds': round(elapsed, 3), 'worker_share': runtime['max_worker_share'],
                   'finalized_slots_per_second': round((head - start) / elapsed, 3),
                   'covered_slots_per_second': round(covered / elapsed, 3),
                   'observations': observations, 'verified_pages': pages, 'capacity': capacity,
                   'verified_outage_pages': len(outage_pages), 'verified_outage_slots': outage_slots,
                   'quotes_after_backlog_created': during, 'quotes_after_archive': later}


def verify_live_history_restore(parser_url, token, archive_url, pages, qualified, restart, *, before=None):
    path = f'{parser_url}/internal/chains/{CHAIN}'

    def read(suffix, body=None, *, timeout=10):
        reply = read_http(path + suffix, token, body, timeout=timeout)
        result = reply.get('body') or {}
        require(reply['http_status'] == 200,
                f'live-history-restore-http:{suffix}:{reply["http_status"]}:{result.get("error")}')
        return result

    first = pages[0]['from']
    revision = pages[0]['canonical_revision']
    cursor = first
    batches = []
    pins = []
    batch_bytes = 0
    for page in pages:
        require(page['from'] == cursor and page['to'] >= cursor and page['canonical_revision'] == revision,
                'live-history-restore-archive-range')
        require(0 < page['bytes'] <= 16 << 20, 'live-history-restore-archive-size')
        if batch_bytes + page['bytes'] > 64 << 20:
            batches.append((pins, cursor - 1, batch_bytes))
            pins, batch_bytes = [], 0
        pins.append({'page_sha256': page['sha256'], 'manifest_sha256': page['manifest_sha256']})
        batch_bytes += page['bytes']
        cursor = page['to'] + 1
    batches.append((pins, cursor - 1, batch_bytes))

    def coverage(state, end):
        return [(row['from'], row['to']) for row in state['covered_ranges']] == [(first, end)]

    if before is None:
        before = qualified()
    initial = read('/history-status', {'paused': True})['queue']
    require(initial['paused'] and not initial['revoked'] and initial['records'] == 0
            and not initial['covered_ranges'], 'live-history-restore-initial-state')
    invalid = copy.deepcopy(batches[0][0])
    manifest = invalid[-1]['manifest_sha256']
    invalid[-1]['manifest_sha256'] = ('0' if manifest[0] != '0' else '1') + manifest[1:]
    rejected = read_http(path + '/history-restore', token, {'pages': invalid}, timeout=40)
    require(rejected['http_status'] == 503
            and (rejected.get('body') or {}).get('error') == 'HISTORY_ARCHIVE_DIGEST',
            'live-history-restore-bad-pin-accepted')
    empty = read('/history-status')['queue']
    require(empty['records'] == 0 and not empty['covered_ranges'],
            'live-history-restore-bad-pin-partial-write')

    imports = []
    for pins, end, size in batches:
        started = time.monotonic()
        restored = read('/history-restore', {'pages': list(reversed(pins))}, timeout=40)
        elapsed_ms = round((time.monotonic() - started) * 1000, 3)
        require(restored['restored'] == len(pins) and restored['canonical_revision'] == revision
                and coverage(restored, end), 'live-history-restore-coverage')
        imports.append({'pages': len(pins), 'through': end, 'bytes': size, 'elapsed_ms': elapsed_ms})
    after = qualified()
    previous, current = before['snapshot'], after['snapshot']
    require(all(current[key] == previous[key] for key in ('writer_epoch', 'canonical_epoch'))
            and current['block']['number_or_slot'] >= previous['block']['number_or_slot'],
            'live-history-restore-online-fence')
    end = pages[-1]['to']
    for pins, _, _ in batches:
        repeated = read('/history-restore', {'pages': pins}, timeout=40)
        require(repeated['restored'] == 0 and repeated['canonical_revision'] == revision
                and coverage(repeated, end), 'live-history-restore-idempotence')

    withdrawn, recovered = restart(after)
    snapshot = recovered['snapshot']
    require(snapshot['writer_epoch'] > current['writer_epoch']
            and snapshot['canonical_epoch'] == current['canonical_epoch']
            and snapshot['block']['number_or_slot'] >= current['block']['number_or_slot'],
            'live-history-restore-restart-fence')
    persisted = read('/history-status')['queue']
    require(persisted['canonical_revision'] == revision and not persisted['revoked']
            and persisted['records'] == persisted['archived_records'] == len(pages)
            and coverage(persisted, end), 'live-history-restore-restart-coverage')
    for page in pages:
        receipt = read(f'/history-archive/{persisted["dataset_hash"]}/{revision}/{page["from"]}/{page["to"]}')
        obj = f'{archive_url}/solana-history/v1/{page["sha256"]}'
        manifest = receipt['manifest']
        require(receipt['manifest_sha256'] == page['manifest_sha256']
                and receipt['page_url'] == obj + '/page.json'
                and receipt['manifest_url'] == obj + '/manifest.json'
                and manifest['dataset'] == persisted['dataset'] and manifest['canonical_revision'] == revision
                and manifest['page_sha256'] == page['sha256'] and manifest['page_bytes'] == page['bytes']
                and (manifest['from'], manifest['to']) == (page['from'], page['to']),
                'live-history-restore-restart-receipt')
    return {'passed': True, 'from': first, 'to': end, 'imports': imports,
            'bad_pin_rejected': True, 'repeat_restored': 0,
            'before': before, 'after': after, 'withdrawn_quotes': withdrawn, 'recovered': recovered}


def validate_outage_options(endpoint, fallback_endpoint, witness_endpoint, offline_seconds, history_endpoints=()):
    require(offline_seconds >= 0, 'live-outage-duration')
    if not offline_seconds:
        return
    def hostname(url):
        return (urllib.parse.urlsplit(url).hostname or '').rstrip('.')

    sources = {hostname(url) for url in (endpoint, fallback_endpoint, *history_endpoints) if url}
    witness_host = hostname(witness_endpoint or '')
    require(witness_host and witness_host not in sources, 'live-outage-requires-independent-witness')


def live_outage_anchors(previous, quoted, records):
    # The quote may follow a newer RPC refresh than the first post-restart baseline.
    last = previous
    for record in records:
        current = record['reference']
        require(current['journal_seq'] == last['journal_seq'] + 1
                and current['block']['chain_key'] == quoted['block']['chain_key']
                and current['canonical_epoch'] == quoted['canonical_epoch'],
                'live-outage-journal-continuity')
        if current['writer_epoch'] > previous['writer_epoch']:
            require(record['kind'] == 'ONLINE_BASELINE_COMMIT'
                    and current['writer_epoch'] == quoted['writer_epoch']
                    and current['online_generation'] <= quoted['online_generation']
                    and current['journal_seq'] <= quoted['journal_seq']
                    and current['block']['number_or_slot'] <= quoted['block']['number_or_slot']
                    and (current['journal_seq'] != quoted['journal_seq'] or current == quoted)
                    and (current['block']['number_or_slot'] != quoted['block']['number_or_slot']
                         or current['block'] == quoted['block']),
                    'live-outage-journal-recovery-baseline')
            return last, current
        require(current['writer_epoch'] == previous['writer_epoch']
                and current['block']['number_or_slot'] >= last['block']['number_or_slot'],
                'live-outage-journal-continuity')
        last = current
    raise VerificationError('live-outage-journal-recovery-missing')


def live_outage_gap(stopped, baseline, gaps, history):
    old_slot, new_slot = (ref['block']['number_or_slot'] for ref in (stopped, baseline))
    require(baseline['canonical_epoch'] == stopped['canonical_epoch']
            and all(baseline[key] > stopped[key] for key in ('online_generation', 'writer_epoch', 'journal_seq')),
            'live-outage-recovery-fence')
    matching = [gap for gap in gaps if gap['reason'] == 'HEAD_FIRST_HISTORY_DECOUPLED'
                and old_slot + 1 == gap['from'] <= gap['to'] == new_slot - 1]
    require(len(matching) == 1, 'live-outage-missing-gap')
    gap = matching[0]
    queue = history.get('queue') or {}
    require((history.get('max_worker_share') == 0 or queue.get('paused') is True)
            and queue.get('enabled') and queue.get('history_independent')
            and not queue.get('revoked') and queue.get('records') == 0,
            f'live-outage-history-worked:paused={queue.get("paused")}:records={queue.get("records")}'
            f':runtime_error={history.get("runtime_error")}')
    require(any(row['from'] <= gap['from'] and row['to'] >= gap['to']
                for row in queue['missing_ranges']), 'live-outage-gap-not-in-queue')
    return gap


def run_live_quote(endpoint, parser_bin, router_bin, *, bank_directory, catalog, cross_dex=None,
                   refresh_count=0, restart_parser=False, witness_endpoint=None, browser_check=False,
                   advanced_clmm=False, account_batch_size=None, reference_reader=None,
                   fallback_endpoint=None, verify_rpc_failover=False, source_evidence_bin=None,
                   history_pages=0, history_endpoints=(), history_parallel_pages=1,
                   history_capacity_seconds=None, history_rpc_read_timeout_ms=None,
                   history_archive_max_bytes=None, history_capacity_backlog_slots=None,
                   history_witness_transaction_metadata=False,
                   history_dedicated_rpc_pacing=False, verify_history_restore=False, offline_seconds=0):
    validate_outage_options(endpoint, fallback_endpoint, witness_endpoint, offline_seconds, history_endpoints)
    require(not verify_history_restore or history_pages, 'live-history-restore-requires-archives')
    require(history_parallel_pages == 1 or (
        history_pages and 2 <= history_parallel_pages <= MAX_HISTORY_PARALLEL_PAGES),
            'live-history-parallel-pages-requires-history')
    require(history_archive_max_bytes is None or (history_pages and 1 <= history_archive_max_bytes <= (4 << 30)),
            'live-history-archive-bytes-requires-history-and-valid-budget')
    require(history_capacity_seconds is None or (history_pages and 30 <= history_capacity_seconds <= 300),
            'live-history-capacity-requires-history-and-bounded-window')
    require(history_capacity_backlog_slots is None or (history_capacity_seconds is not None
            and 1 <= history_capacity_backlog_slots <= 1000),
            'live-history-backlog-requires-capacity-and-bounded-slots')
    require(history_rpc_read_timeout_ms is None or (history_pages and 1 <= history_rpc_read_timeout_ms <= 15000),
            'live-history-rpc-read-timeout-requires-history-and-bounded-timeout')
    if history_dedicated_rpc_pacing:
        def hostname(url):
            return (urllib.parse.urlsplit(url).hostname or '').rstrip('.').lower()

        online_hosts = {hostname(url) for url in (endpoint, fallback_endpoint) if url}
        history_hosts = {hostname(url) for url in history_endpoints}
        require(history_pages and history_hosts and '' not in history_hosts
                and history_hosts.isdisjoint(online_hosts), 'live-history-pacing-requires-dedicated-rpc')
    if verify_rpc_failover:
        require(fallback_endpoint and fallback_endpoint.rstrip('/') != endpoint.rstrip('/'),
                'live-rpc-failover-requires-distinct-endpoints')
    if history_pages:
        sources = [url for url in (endpoint, fallback_endpoint, *history_endpoints) if url]
        require(1 <= history_pages <= 8 and witness_endpoint
                and witness_endpoint.rstrip('/') not in {url.rstrip('/') for url in sources},
                'live-history-requires-independent-witness')
    binaries = {'parser': parser_bin, 'router': router_bin}
    capacity_binaries = ({alias: capacity_binary(path) for alias, path in binaries.items()}
                         if history_capacity_seconds is not None else None)
    outage_binaries = ({alias: capacity_binary(path) for alias, path in binaries.items()}
                       if offline_seconds else None)
    labels = ('cpmm', cross_dex) if cross_dex in ('orca', 'clmm') else DEFAULT_LABELS
    fixtures = [FixedBankRPC(label, clmm_window='nearest-three', bank_directory=bank_directory,
                             catalog=catalog, reference_reader=reference_reader) for label in labels]
    pools = live_pool_configs(fixtures, endpoint, cross_dex=cross_dex, advanced_clmm=advanced_clmm)
    expected = {pool['id']: pool['protocol'] for pool in pools}

    def stop(child):
        if child.poll() is None:
            child.terminate()
            try:
                child.wait(timeout=10)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait()

    with tempfile.TemporaryDirectory(prefix='xone-live-solana-quote-') as directory, ExitStack() as stack:
        root = Path(directory)
        parser_port, router_port = free_port(), free_port()
        token = secrets.token_urlsafe(32)
        configs = make_configs(fixtures[0], root, 'http://127.0.0.1:1', parser_port, router_port, token)
        rpc_urls = [endpoint]
        if fallback_endpoint:
            rpc_urls.append(fallback_endpoint)
        if verify_rpc_failover:
            primary_enabled, fallback_enabled = threading.Event(), threading.Event()
            primary_enabled.set()
            primary_url, primary_rejected = stack.enter_context(live_rpc_switch(endpoint, primary_enabled))
            fallback_url, fallback_rejected = stack.enter_context(live_rpc_switch(fallback_endpoint, fallback_enabled))
            rpc_urls = [primary_url, fallback_url]
        configs['parser']['chains'][0].update(rpc_urls=rpc_urls, pools=pools)
        if account_batch_size is not None:
            configs['parser']['chains'][0]['solana_rpc_account_batch_size'] = account_batch_size
        configs['parser']['startup']['max_baseline_age_ms'] = 120000
        configs['parser']['journal']['request_timeout_ms'] = 60000
        configs['parser']['journal']['poll_interval_ms'] = 30000
        if history_pages:
            archive_root = root / 'history-objects'
            object_max_bytes = CAPACITY_ARCHIVE_BYTES if history_capacity_seconds is not None else ARCHIVE_BYTES
            archive_url = stack.enter_context(serve_archive(archive_root, token, max_bytes=object_max_bytes))
            configs['parser']['history'].update(enabled=True, solana_archive_offload=True)
            if history_parallel_pages > 1:
                configs['parser']['history']['solana_parallel_pages'] = history_parallel_pages
            if history_archive_max_bytes is not None:
                configs['parser']['history']['solana_archive_max_bytes'] = history_archive_max_bytes
            if history_rpc_read_timeout_ms is not None:
                configs['parser']['history']['solana_rpc_read_timeout_ms'] = history_rpc_read_timeout_ms
            if history_dedicated_rpc_pacing:
                configs['parser']['history']['solana_dedicated_rpc_pacing'] = True
            if history_endpoints:
                configs['parser']['history']['solana_rpc_urls'] = {CHAIN: list(history_endpoints)}
            configs['parser']['journal'].update(
                checkpoint_store={'base_url': archive_url, 'allow_plaintext_development': True},
                source_auth_tokens={archive_url: token},
            )
        replay_share = configs['parser']['history']['max_worker_share']
        if offline_seconds:
            configs['parser']['history'].update(enabled=True, max_worker_share=0.0)
        configs['router']['routing']['max_state_age_ms'] = 120000
        if cross_dex:
            configs['router']['routing']['max_hops'] = 2
        if browser_check:
            configs['router']['api']['cors_allowed_origins'] = ['http://127.0.0.1:5173']
        children = {}
        commands = {}

        def configure(alias, binary):
            configs[alias]['journal']['max_payload_bytes'] = 64 * 1024 * 1024
            config = root / (alias + '.json')
            config.write_text(json.dumps(configs[alias]))
            config.chmod(0o600)
            commands[alias] = [str(binary), '--config', str(config)]

        def start(alias, processes=stack):
            log = processes.enter_context((root / (alias + '.log')).open('a'))
            measured = capacity_binaries or outage_binaries
            if measured is not None:
                require(capacity_binary(commands[alias][0]) == measured[alias.removeprefix('cold-')],
                        'live-evidence-binary-changed-before-start:' + alias)
            child = subprocess.Popen(commands[alias], stdout=log, stderr=subprocess.STDOUT)
            processes.callback(stop, child)
            children[alias] = child

        def wait_router_live(alias, address):
            deadline = time.monotonic() + 20
            while children[alias].poll() is None and time.monotonic() < deadline:
                if read_http(address + '/health/live', token)['http_status'] == 200:
                    return
                time.sleep(0.05)
            raise VerificationError('live-cold-router-did-not-start:' + alias)

        for alias, binary in binaries.items():
            configure(alias, binary)
            start(alias)
        router_url = f'http://127.0.0.1:{router_port}'
        publications = []

        def scope(address):
            reply = read_http(address + '/v1/quote-options', token)
            return next((row for row in reply.get('body', {}).get('chains', [])
                         if row['chainKey'] == CHAIN), {})

        def qualified(after=None, *, prefix='', writer_after=None, recovery_started=None, check_history_gaps=False):
            parser_alias, router_alias = prefix + 'parser', prefix + 'router'
            owner = 'http://' + configs[parser_alias]['api']['listen']
            address = 'http://' + configs[router_alias]['api']['listen']
            tracked = not prefix and source_evidence_bin is not None
            deadline = time.monotonic() + 75
            timings = {}

            def measure(key):
                timings.setdefault(key, round((time.monotonic() - recovery_started) * 1000, 3))

            while time.monotonic() < deadline and all(
                    children[alias].poll() is None for alias in (parser_alias, router_alias)):
                if recovery_started is not None:
                    reply = read_http(f'{owner}/internal/chains/{CHAIN}/baseline', token)
                    published = reply.get('body') or {}
                    if reply['http_status'] == 200:
                        ref = published['reference']
                        if ((writer_after is None or ref['writer_epoch'] > writer_after)
                                and (after is None or (ref['canonical_epoch'] == after['canonical_epoch']
                                     and ref['block']['number_or_slot'] > after['block']['number_or_slot']))
                                and {pool['pool_id'] for pool in published['pools']} == expected.keys()):
                            measure('first_qualified_baseline_ms')
                chain = scope(address)
                if chain.get('ready'):
                    available = {pool['poolId']: pool['protocol'] for pool in chain['pools'] if pool['available']}
                    if available == expected:
                        snapshot = chain['snapshotRef']
                        if ((after is None or snapshot['block']['number_or_slot'] > after['block']['number_or_slot'])
                                and (writer_after is None or snapshot['writer_epoch'] > writer_after)):
                            if tracked or prefix or recovery_started is not None or check_history_gaps:
                                if recovery_started is None:
                                    reply = read_http(f'{owner}/internal/chains/{CHAIN}/baseline', token)
                                    published = reply.get('body') or {}
                                if reply['http_status'] != 200 or published.get('reference') != snapshot:
                                    time.sleep(1)
                                    continue
                            if recovery_started is not None:
                                measure('first_qualified_scope_ms')
                            quotes = live_scope_quotes(
                                address, token, snapshot, pools, cross_dex=cross_dex,
                                on_first_quote=(lambda: measure('first_fast_quote_ms'))
                                if recovery_started is not None else None,
                                expected_history_gaps=published['history_gaps'] if check_history_gaps else None,
                            )
                            observed = {'snapshot': snapshot, 'pools': available, 'quotes': quotes}
                            if recovery_started is not None:
                                observed['timings'] = timings
                            if recovery_started is not None or check_history_gaps:
                                observed['history_gaps'] = published['history_gaps']
                            if witness_endpoint:
                                observed['block_witness'] = live_block_witness(snapshot, witness_endpoint)
                            if tracked and (
                                    not publications or publications[-1][0]['reference'] != snapshot):
                                source = None
                                if verify_rpc_failover:
                                    source = primary_url if primary_enabled.is_set() else fallback_url
                                publications.append((published, source))
                            return observed
                time.sleep(1)
            diagnostic = {alias: (root / (alias + '.log')).read_bytes()[-800:].decode(errors='replace')
                          for alias in (parser_alias, router_alias)}
            raise VerificationError(f'live-solana-pool-scope-unavailable: {diagnostic}')

        def withdrawn_quotes(markets, timeout, *, address=router_url):
            deadline = time.monotonic() + timeout
            while time.monotonic() < deadline:
                if not scope(address).get('ready'):
                    break
                time.sleep(1)
            withdrawn = []
            for market in markets:
                sell, buy = market['sell'], market['buy']
                for path, request in live_quote_requests(sell, buy, len(market['exact_in_pools'])):
                    reply = read_http(address + path, token, request)
                    require(reply['http_status'] == 503 and reply['body'].get('error') == 'CHAIN_NOT_READY',
                            f'live-quote-not-withdrawn:{request["kind"]}:{sell}')
                    withdrawn.append({'kind': request['kind'], 'sell': sell, 'buy': buy, 'http_status': 503})
            return withdrawn

        def restore_cold_history(pages, markets):
            cold_parser = f'http://127.0.0.1:{free_port()}'
            cold_router = f'http://127.0.0.1:{free_port()}'
            unavailable = {}
            try:
                with ExitStack() as cold:
                    enabled = threading.Event()
                    switches = [cold.enter_context(live_rpc_switch(url, enabled))
                                for url in (endpoint, fallback_endpoint) if url]
                    for alias, binary, address in (
                            ('parser', parser_bin, cold_parser), ('router', router_bin, cold_router)):
                        name = 'cold-' + alias
                        config = copy.deepcopy(configs[alias])
                        config['api']['listen'] = urllib.parse.urlsplit(address).netloc
                        state_path = root / name / 'state'
                        require(not state_path.exists(), 'live-history-restore-nonempty-state')
                        config['state']['path'] = str(state_path)
                        config['journal']['source_urls'] = [cold_parser]
                        if alias == 'parser':
                            config['chains'][0]['rpc_urls'] = [url for url, _ in switches]
                            # Keep the original history dataset identity when the online RPCs are gated.
                            config['history']['solana_rpc_urls'] = {CHAIN: list(history_endpoints or rpc_urls)}
                            config['history']['max_worker_share'] = 0.0
                        else:
                            config['journal']['source_auth_tokens'] = {cold_parser: token}
                        configs[name] = config
                        configure(name, binary)
                    start('cold-router', cold)
                    wait_router_live('cold-router', cold_router)
                    start('cold-parser', cold)
                    deadline = time.monotonic() + 20
                    while not all(rejected.is_set() for _, rejected in switches):
                        require(children['cold-parser'].poll() is None and time.monotonic() < deadline,
                                'live-history-restore-online-source-denial-not-observed')
                        time.sleep(0.05)
                    before = read_http(f'{cold_parser}/internal/chains/{CHAIN}/baseline', token)
                    require(before['http_status'] != 200, 'live-history-restore-published-without-current-source')
                    first = pages[0]
                    manifest = read_http(f'{archive_url}/solana-history/v1/{first["sha256"]}/manifest.json', token)
                    require(manifest['http_status'] == 200 and manifest['body_sha256'] == first['manifest_sha256'],
                            'live-history-restore-archive-unavailable-during-outage')
                    unavailable = {
                        'online_rpc_rejections': len(switches),
                        'parser_baseline_http_status': before['http_status'],
                        'available_archive_manifest_sha256': first['manifest_sha256'],
                        'withdrawn_quotes': withdrawn_quotes(markets, 10, address=cold_router),
                    }
                    stop(children['cold-parser'])
                    enabled.set()
                    started = time.monotonic()
                    start('cold-parser', cold)
                    current = qualified(prefix='cold-', recovery_started=started)
                    require(current['snapshot']['block']['number_or_slot'] > pages[-1]['to'],
                            'live-history-restore-quote-not-newer-than-archive')

                    def restart(observed):
                        stop(children['cold-parser'])
                        withdrawn = withdrawn_quotes(observed['quotes'], 30, address=cold_router)
                        start('cold-parser', cold)
                        recovered = qualified(prefix='cold-', writer_after=observed['snapshot']['writer_epoch'])
                        return withdrawn, recovered

                    report = verify_live_history_restore(
                        cold_parser, token, archive_url, pages,
                        lambda: qualified(prefix='cold-'), restart, before=current,
                    )
                    return dict(report, before_current_source=unavailable)
            except VerificationError as error:
                return {'passed': False, 'reason': str(error), 'before_current_source': unavailable}

        def run_history(initial, *, outage_gap=None):
            latest, result['history_backfill'] = observe_live_history(
                f'http://127.0.0.1:{parser_port}', token, initial, qualified,
                archive_root, archive_url, history_pages, witness_endpoint, history_capacity_seconds,
                capacity_backlog_slots=history_capacity_backlog_slots,
                sample_processes=(lambda: sample_capacity_processes(children)) if capacity_binaries is not None else None,
                outage_gap=outage_gap,
                transaction_metadata=history_witness_transaction_metadata,
            )
            if capacity_binaries is not None:
                require({alias: capacity_binary(path) for alias, path in binaries.items()} == capacity_binaries,
                        'live-history-capacity-binary-changed-during-run')
                result['history_backfill']['capacity']['executables'] = capacity_binaries
            result['history_backfill']['archive_object_max_bytes'] = object_max_bytes
            require(result['history_backfill']['parallel_pages'] == history_parallel_pages,
                    'live-history-parallel-pages-mismatch')
            require(result['history_backfill']['dedicated_rpc_pacing'] == history_dedicated_rpc_pacing,
                    'live-history-dedicated-rpc-pacing-mismatch')
            require(history_rpc_read_timeout_ms is None
                    or result['history_backfill']['rpc_read_timeout_ms'] == history_rpc_read_timeout_ms,
                    'live-history-rpc-read-timeout-mismatch')
            require(history_archive_max_bytes is None
                    or result['history_backfill']['archive_max_bytes'] == history_archive_max_bytes,
                    'live-history-archive-bytes-mismatch')
            result['history_backfill']['verified_sources'] = verified_history_sources(
                history_endpoints or rpc_urls, result['history_backfill']['verified_pages'],
            )
            if verify_history_restore:
                pages = result['history_backfill']['verified_pages'][:history_pages]
                if len(pages) < history_pages:
                    result['history_restore'] = {'passed': False, 'reason': 'VERIFIED_ARCHIVES_INCOMPLETE'}
                else:
                    result['history_restore'] = restore_cold_history(pages, latest['quotes'])
            return latest

        result = qualified()
        latest = result
        if history_pages and not offline_seconds:
            latest = run_history(result)
        if verify_rpc_failover:
            fallback_rejected.clear()
            primary_enabled.clear()
            withdrawn = withdrawn_quotes(result['quotes'], 75)
            require(primary_rejected.is_set() and fallback_rejected.is_set()
                    and children['parser'].poll() is None, 'live-rpc-outage-not-observed')
            fallback_enabled.set()
            previous = latest['snapshot']
            latest = qualified(after=previous)
            current = latest['snapshot']
            require(current['writer_epoch'] == previous['writer_epoch']
                    and current['canonical_epoch'] == previous['canonical_epoch']
                    and current['online_generation'] > previous['online_generation']
                    and current['journal_seq'] > previous['journal_seq'] + 1
                    and children['parser'].poll() is None, 'live-rpc-failover-fence')
            result['rpc_failover'] = {'withdrawn_quotes': withdrawn, 'recovered': latest}
        if refresh_count:
            result['refreshed'] = []
            for _ in range(refresh_count):
                previous = latest['snapshot']
                latest = qualified(after=previous)
                current = latest['snapshot']
                require(current['writer_epoch'] == previous['writer_epoch']
                        and current['canonical_epoch'] == previous['canonical_epoch']
                        and current['online_generation'] > previous['online_generation']
                        and current['journal_seq'] > previous['journal_seq'], 'live-rpc-refresh-fence')
                result['refreshed'].append(latest)
        if restart_parser:
            stop(children['parser'])
            result['withdrawn_quotes'] = withdrawn_quotes(latest['quotes'], 30)
            start('parser')
            previous = latest['snapshot']
            recovered = qualified(after=previous)
            current = recovered['snapshot']
            require(all(current[key] > previous[key] for key in ('online_generation', 'writer_epoch', 'journal_seq')),
                    'live-parser-restart-fence')
            result['recovered'] = recovered
            latest = recovered
        if offline_seconds:
            previous = latest['snapshot']
            history_url = f'http://127.0.0.1:{parser_port}/internal/chains/{CHAIN}/history-status'
            if history_pages:
                paused = live_history_read(history_url, token, body={'paused': True})
                require(paused['queue']['paused'] is True, 'live-outage-history-pause')
            stop(children['router'])
            stop(children['parser'])
            offline_started = time.monotonic()
            stopped_at = int(time.time() * 1000)
            print(json.dumps({'state': 'SERVICES_OFFLINE', 'planned_offline_seconds': offline_seconds,
                              'all_services_stopped_at_unix_ms': stopped_at,
                              'before_slot': previous['block']['number_or_slot']}), file=sys.stderr, flush=True)
            while time.monotonic() - offline_started < offline_seconds:
                time.sleep(max(0, offline_seconds - (time.monotonic() - offline_started)))
            observed_offline_ms = int((time.monotonic() - offline_started) * 1000)
            require(observed_offline_ms >= offline_seconds * 1000, 'live-outage-interval-too-short')
            cold_path = root / 'outage-cold-router-state'
            require(not cold_path.exists(), 'live-outage-router-state-already-exists')
            configs['router']['state']['path'] = str(cold_path)
            configure('router', router_bin)
            start('router')
            wait_router_live('router', router_url)
            refused = withdrawn_quotes(latest['quotes'], 10)
            if history_pages:
                configs['parser']['history']['max_worker_share'] = replay_share
                configure('parser', parser_bin)
            recovery_started = time.monotonic()
            start('parser')
            recovered = qualified(after=previous, writer_after=previous['writer_epoch'],
                                  recovery_started=recovery_started, check_history_gaps=True)
            owner_url = f'http://127.0.0.1:{parser_port}/internal/chains/{CHAIN}'
            journal = read_http(f'{owner_url}/journal?after={previous["journal_seq"]}', token)
            require(journal['http_status'] == 200, 'live-outage-journal-unavailable')
            stopped, first_baseline = live_outage_anchors(previous, recovered['snapshot'], journal['body'])
            history = live_history_read(history_url, token)
            gap = live_outage_gap(stopped, first_baseline, recovered['history_gaps'], history)
            first_baseline_witness = (recovered['block_witness'] if first_baseline == recovered['snapshot']
                                      else live_block_witness(first_baseline, witness_endpoint))
            continued = qualified(after=recovered['snapshot'], check_history_gaps=True)
            current = continued['snapshot']
            quoted = recovered['snapshot']
            require(current['writer_epoch'] == quoted['writer_epoch']
                    and current['canonical_epoch'] == quoted['canonical_epoch']
                    and current['online_generation'] > quoted['online_generation']
                    and current['journal_seq'] > quoted['journal_seq'], 'live-outage-continued-fence')
            require(gap in continued['history_gaps'], 'live-outage-continued-gap-missing')
            require(outage_binaries == {alias: capacity_binary(path) for alias, path in binaries.items()},
                    'live-outage-binary-changed-during-run')
            result['outage'] = {
                'passed': True, 'planned_offline_seconds': offline_seconds, 'observed_offline_ms': observed_offline_ms,
                'all_services_stopped_at_unix_ms': stopped_at, 'before_snapshot': previous,
                'last_owner_snapshot': stopped, 'first_owner_baseline': first_baseline,
                'first_owner_baseline_witness': first_baseline_witness,
                'history_gap': gap, 'history_records': history['queue']['records'],
                'cold_quote_refusals': refused, 'recovered': recovered, 'continued': continued,
                'executables': outage_binaries,
            }
            latest = continued
            if history_pages:
                latest = run_history(continued, outage_gap=gap)
        if browser_check:
            browser_input = dict(router=router_url, token=token, chain=CHAIN, pools=latest['pools'],
                                 markets=latest['quotes'], snapshot=latest['snapshot'],
                                 hops=2 if cross_dex else 1)
            subprocess.run(
                ['node', str(ROOT / 'frontend/test/solana-live-quotes-browser.mjs')],
                input=json.dumps(browser_input), text=True, stdout=subprocess.DEVNULL,
                check=True, timeout=90,
            )
            result['browser_quotes_verified'] = True
        if source_evidence_bin is not None:
            stop(children['parser'])
            result['source_wal'] = replay_live_source_wal(source_evidence_bin, root / 'parser.json', publications)
        return result


def main():
    parser=argparse.ArgumentParser(description=__doc__);subs=parser.add_subparsers(dest='command',required=True)
    prepare=subs.add_parser('prepare');prepare.add_argument('--output',type=Path,required=True)
    prepare.add_argument('--labels', nargs='+', choices=tuple(SPECS), default=DEFAULT_LABELS)
    run=subs.add_parser('run');run.add_argument('--output',type=Path,required=True);run.add_argument('--labels',nargs='+',choices=list(SPECS),default=DEFAULT_LABELS);run.add_argument('--parser-bin',type=Path,default=ROOT/'chain-parser-rust/target/debug/chain-parser-rust');run.add_argument('--router-bin',type=Path,default=ROOT/'dex-router/target/debug/dex-router');run.add_argument('--timeout',type=int,default=45)
    run.add_argument('--quote-only', action='store_true', help='verify address-free ExactIn and ExactOut against the native program in both directions')
    live = subs.add_parser('live-quote', help='verify the live three-pool Solana graph and address-free quotes')
    live.add_argument('--endpoint', default='https://api.mainnet-beta.solana.com')
    live.add_argument('--fallback-endpoint', help='secondary finalized HTTP RPC for the Parser')
    live.add_argument('--verify-rpc-failover', action='store_true',
                      help='verify quote withdrawal during RPC outage and recovery on the secondary')
    live.add_argument('--cross-dex', nargs='?', const='orca', choices=('orca', 'clmm', 'both'),
                      help='verify two-hop routing through Raydium CPMM with Orca, Raydium CLMM or both')
    live.add_argument('--restart-parser', action='store_true', help='verify quote withdrawal and live Parser recovery')
    live.add_argument('--offline-seconds', type=int, default=0,
                      help='stop both services, then verify cold live recovery with history work paused')
    refresh = live.add_mutually_exclusive_group()
    refresh.add_argument('--verify-refresh', dest='refresh_count', action='store_const', const=2,
                         help='verify two finalized RPC refreshes without restarting')
    refresh.add_argument('--refresh-count', type=int, help='number of finalized RPC refreshes to verify')
    live.set_defaults(refresh_count=0)
    live.add_argument('--witness-endpoint', help='independent HTTP RPC for observed finalized block headers')
    live.add_argument('--history-pages', type=int, choices=range(1, 9), metavar='1..8', default=0,
                      help='minimum independently verified archived pages (exact target without a capacity window)')
    live.add_argument('--verify-history-restore', action='store_true',
                      help='restore witnessed history pages into an empty Parser and verify restart and quotes')
    live.add_argument('--history-endpoint', action='append', default=[],
                      help='finalized history-only RPC, repeat in failover order')
    live.add_argument('--history-parallel-pages', type=int, choices=range(1, MAX_HISTORY_PARALLEL_PAGES + 1),
                      metavar=f'1..{MAX_HISTORY_PARALLEL_PAGES}', default=1,
                      help='maximum number of finalized history pages read together')
    live.add_argument('--history-dedicated-rpc-pacing', action='store_true',
                      help='account replay work separately from waits on explicitly dedicated history RPCs')
    live.add_argument('--history-archive-max-bytes', type=int, metavar='BYTES',
                      help='set the local byte quota for Solana history pages and archive receipts')
    live.add_argument('--history-capacity-seconds', type=int, choices=range(30, 301), metavar='30..300',
                      help='require independently verified backlog clearance faster than the finalized head')
    live.add_argument('--history-witness-transaction-metadata', action='store_true',
                      help='independently verify archived transaction messages and execution metadata')
    live.add_argument('--history-capacity-backlog-slots', type=int, choices=range(1, 1001), metavar='1..1000',
                      help='pause historical replay until at least this many finalized slots are pending')
    live.add_argument('--history-rpc-read-timeout-ms', type=int, metavar='1..15000',
                      help='set the total RPC deadline for each historical page and its fallbacks')
    live.add_argument('--advanced-clmm', action='store_true',
                      help='use the Raydium CLMM profile for rewards, orders and bitmap extension')
    live.add_argument('--account-batch-size', type=int, choices=range(2, 101), metavar='2..100',
                      help='maximum accounts per finalized RPC batch, including the Clock guard')
    live.add_argument('--browser-check', action='store_true', help='also verify quotes using Chrome at the local frontend')
    live.add_argument('--parser-bin', type=Path, default=ROOT/'chain-parser-rust/target/debug/chain-parser-rust')
    live.add_argument('--router-bin', type=Path, default=ROOT/'dex-router/target/debug/dex-router')
    live.add_argument('--source-evidence-bin', type=Path, help='replay all checked snapshots from the stopped Parser source WAL')
    verify=subs.add_parser('verify-recorded');verify.add_argument('--result',type=Path,required=True)
    grid = subs.add_parser('verify-quote-grid', help='replay the three retained address-free grids against original SBF')
    grid.add_argument('--input', type=Path, required=True)
    for command in (run, grid):
        command.add_argument('--bound-grid', action='store_true', help='also require caller-bound quote and plan evidence')
    for command in (prepare,run):command.add_argument('--clmm-window',choices=CLMM_WINDOWS,default='full-captured')
    for command in (prepare, run, verify, live, grid):
        command.add_argument('--bank-directory', type=Path, default=BANK_DIRECTORY)
        command.add_argument('--catalog', type=Path, default=CATALOG)
    live.set_defaults(bank_directory=None, catalog=None)
    args=parser.parse_args()
    bank_inputs = {'bank_directory': (args.bank_directory or BANK_DIRECTORY).resolve(),
                   'catalog': (args.catalog or CATALOG).resolve()}
    if args.command == 'live-quote':
        try:
            validate_outage_options(args.endpoint, args.fallback_endpoint, args.witness_endpoint,
                                    args.offline_seconds, args.history_endpoint)
        except VerificationError as error:
            live.error(str(error))
        if args.refresh_count < 0:
            live.error('--refresh-count must be non-negative')
        if args.advanced_clmm and args.cross_dex == 'orca':
            live.error('--advanced-clmm requires Raydium CLMM in the selected scope')
        if args.verify_rpc_failover and not args.fallback_endpoint:
            live.error('--verify-rpc-failover requires --fallback-endpoint')
        if args.history_pages and not args.witness_endpoint:
            live.error('--history-pages requires --witness-endpoint')
        if args.verify_history_restore and not args.history_pages:
            live.error('--verify-history-restore requires --history-pages')
        if args.history_endpoint and not args.history_pages:
            live.error('--history-endpoint requires --history-pages')
        if args.history_parallel_pages > 1 and not args.history_pages:
            live.error('--history-parallel-pages above 1 requires --history-pages')
        if args.history_dedicated_rpc_pacing and not (args.history_pages and args.history_endpoint):
            live.error('--history-dedicated-rpc-pacing requires --history-pages and --history-endpoint')
        if args.history_archive_max_bytes is not None:
            if not args.history_pages:
                live.error('--history-archive-max-bytes requires --history-pages')
            if not 1 <= args.history_archive_max_bytes <= (4 << 30):
                live.error('--history-archive-max-bytes must be between 1 and 4294967296')
        if args.history_capacity_seconds is not None and not args.history_pages:
            live.error('--history-capacity-seconds requires --history-pages')
        if args.history_witness_transaction_metadata and not args.history_pages:
            live.error('--history-witness-transaction-metadata requires --history-pages')
        if args.history_capacity_backlog_slots is not None and args.history_capacity_seconds is None:
            live.error('--history-capacity-backlog-slots requires --history-capacity-seconds')
        if args.history_rpc_read_timeout_ms is not None:
            if not args.history_pages:
                live.error('--history-rpc-read-timeout-ms requires --history-pages')
            if not 1 <= args.history_rpc_read_timeout_ms <= 15000:
                live.error('--history-rpc-read-timeout-ms must be between 1 and 15000')
        if args.source_evidence_bin is not None and not args.source_evidence_bin.is_file():
            live.error('--source-evidence-bin must point to the built source-evidence-rust binary')
        with ExitStack() as stack:
            if args.bank_directory is None and args.catalog is None:
                bank_inputs = stack.enter_context(archived_live_bank_inputs())
            report = run_live_quote(args.endpoint, args.parser_bin.resolve(), args.router_bin.resolve(),
                                    cross_dex=args.cross_dex, refresh_count=args.refresh_count,
                                    advanced_clmm=args.advanced_clmm, account_batch_size=args.account_batch_size,
                                    fallback_endpoint=args.fallback_endpoint, verify_rpc_failover=args.verify_rpc_failover,
                                    restart_parser=args.restart_parser,
                                    offline_seconds=args.offline_seconds,
                                    witness_endpoint=args.witness_endpoint, browser_check=args.browser_check,
                                    history_pages=args.history_pages,
                                    history_endpoints=args.history_endpoint,
                                    history_parallel_pages=args.history_parallel_pages,
                                    history_dedicated_rpc_pacing=args.history_dedicated_rpc_pacing,
                                    history_capacity_seconds=args.history_capacity_seconds,
                                    history_capacity_backlog_slots=args.history_capacity_backlog_slots,
                                    history_witness_transaction_metadata=args.history_witness_transaction_metadata,
                                    history_rpc_read_timeout_ms=args.history_rpc_read_timeout_ms,
                                    history_archive_max_bytes=args.history_archive_max_bytes,
                                    verify_history_restore=args.verify_history_restore,
                                    source_evidence_bin=args.source_evidence_bin.resolve() if args.source_evidence_bin else None,
                                    **bank_inputs)
        print(json.dumps(report, indent=2))
        if args.history_pages and not report['history_backfill']['passed']:
            raise SystemExit(1)
        if args.verify_history_restore and not report['history_restore']['passed']:
            raise SystemExit(1)
        return
    if args.command=='verify-recorded':print(json.dumps(verify_recorded_case(json.loads(args.result.read_text()),**bank_inputs),indent=2));return
    if args.command == 'verify-quote-grid':
        print(json.dumps(verify_quote_grid(args.input.resolve(), bound_grid=args.bound_grid, **bank_inputs), indent=2))
        return
    if args.command == 'run' and args.bound_grid and not args.quote_only:
        run.error('--bound-grid requires --quote-only')
    output=args.output.resolve();require(output.is_relative_to(ROOT/'integration/artifacts/local'),'process-output-cache-scope');output.mkdir(parents=True,exist_ok=True)
    if args.command=='prepare':
        for label in args.labels:
            fixture=FixedBankRPC(label,clmm_window=args.clmm_window,**bank_inputs);configs=make_configs(fixture,output/label,'http://127.0.0.1:19000',19001,19002,'r01-offline-process-fixture-local-token')
            (output/(label+'-inputs.json')).write_text(json.dumps({'tick_window':tick_window_declaration(fixture),'sourcebank':str(fixture.sourcebank),'fixed_slot':fixture.slot,'clock':fixture.clock,'block':fixture.block,'token_identity':fixture.token_identity(),'pool_config':pool_config(fixture),'normal_configs':configs},indent=2)+'\n')
        print('prepared fixed sourcebank configurations');return
    results=[]
    for label in args.labels:
        r=run_case(label,output/label,args.parser_bin.resolve(),args.router_bin.resolve(),args.timeout,clmm_window=args.clmm_window,quote_only=args.quote_only,bound_grid=args.bound_grid,**bank_inputs);results.append(r)
        print(json.dumps({'case':label,'normal_quote_observed':r['normal_process_quote_observed'],'r01_pool_gross_verified':r['r01_pool_gross_verified'],'selected_plan_recipient_token_delta_verified':r['selected_plan_recipient_token_delta_verified'],'error':r.get('error')}),flush=True)
    summary={'schema_version':3,'clmm_window':args.clmm_window,'requested_labels':args.labels,'cases':[{k:r.get(k) for k in ['case','normal_process_quote_observed','r01_pool_gross_verified','selected_plan_recipient_token_delta_verified','production_router_instruction_execution_verified','error']} for r in results],'all_r01_pool_gross_verified':all(r['r01_pool_gross_verified'] for r in results),'all_selected_plan_recipient_token_deltas_verified':all(r['selected_plan_recipient_token_delta_verified'] for r in results),'after_chain_fees':{'quantity_basis':'after_chain_fees_unavailable','used_to_grant_R01_qualification':False},'production_router_solana_transaction_adapter_claimed':False,'historical_original_bank_verified':False,'source_rebuild_match_claimed':False}
    summary['same_normal_binary_freeze']=same_binary_freeze(results)
    if args.quote_only or all(label == 'cpmm-legacy' for label in args.labels):
        summary['quote_only'] = True
        summary['bound_grid'] = args.bound_grid
    if not summary['same_normal_binary_freeze']:summary.update(all_r01_pool_gross_verified=False,all_selected_plan_recipient_token_deltas_verified=False)
    (output/'summary.json').write_text(json.dumps(summary,indent=2)+'\n')
    if not (summary['all_r01_pool_gross_verified'] and (args.quote_only or summary['all_selected_plan_recipient_token_deltas_verified'])):raise SystemExit(1)

if __name__=='__main__':main()

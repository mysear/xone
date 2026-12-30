#!/usr/bin/env python3
"""Capture Solana state and compare quotes with original SBF in a local bank.

The sourcebank is one RPC getMultipleAccounts observation. Its slot and separate
getBlock response are NOT a historical original-bank proof. Replay deliberately
funds a local payer and two local SPL accounts; every override is reported.
No RPC transaction submission exists in this tool.
"""
import argparse
import base64
import copy
from contextlib import contextmanager
import datetime
from dataclasses import dataclass
from functools import lru_cache
import hashlib
import ipaddress
import json
import os
from pathlib import Path
import re
import secrets
import stat
import struct
import subprocess
import sys
import tempfile
import time
import urllib.parse
import urllib.error
import urllib.request

from configuration import known_rpc_operator
from parser_build_manifest import file_identity, is_hex, read_build_manifest, unique_object, verify_build_artifact
from r01_public_catalog_solana_rebuild import ROOT,BASE,LOADER,VerificationError,require,digest,b58encode,b58decode,bind_programdata,token_delta,programdata_pda,inspect_elf
from r01_public_catalog_solana_rebuild import find_pda as pda
from r01_public_catalog_solana_rebuild import canonical_json_digest

TOKEN='TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA'
TOKEN22='TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb'
MEMO='MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr'
MEMO_CODE='f520eaf096361abbb9639ea4dc3e5388a87b9330e121f476607b87c46ef67954'
CLMM_TOKEN22_UPGRADE_SLOT=460497271
CLMM_TOKEN22_LEGACY_CODE='495e9d7680dd555cb126a6a8e5464af5be9b01f02f2cd70634352722d22e3cad'
CLMM_TOKEN22_UPGRADE_CODE='15a2e615a42e20f31714bbaaee43002ae6f1cda2e8d7118243117ab3c1342e2d'
CLOCK='SysvarC1ock11111111111111111111111111111111'
WSOL='So11111111111111111111111111111111111111112'
COMPUTE_BUDGET='ComputeBudget111111111111111111111111111111'
GENESIS='5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d'
READ_METHODS={'getMultipleAccounts','getBlock','getBlocks','getBlocksWithLimit','getBlockTime','getGenesisHash','minimumLedgerSlot','getFirstAvailableBlock'}
MAX_RPC_RESPONSE_BYTES = 32 << 20
DEPS=ROOT/'integration/artifacts/local/r01-solana-rebuild/python'
CATALOG = BASE / 'catalog.json'
PROJECTION_SCHEMA_COMMIT = '10f0af69d150637d8e3eaaf83b179d640988dd3c'
LINEAGE_FIELDS = ('proto_commit', 'manifest_bytes', 'catalog_revision', 'bank_account_state')


def verify_runtime_lock(lock):
    require(lock['package']=='solders' and lock['version']=='0.29.0','native-runtime-version')
    for ref in lock['files']:
        path=(ROOT/ref['path']).resolve();require(path.is_relative_to(DEPS.resolve()),'native-runtime-cache-scope')
        require(digest(path.read_bytes())==ref['sha256'],'native-runtime-file-pin')
    return lock


@lru_cache(maxsize=1)
def native_imports():
    require(sys.implementation.name == 'cpython' and sys.version_info >= (3, 10),
            'native-runtime-requires-cpython-3.10-or-newer')
    verify_runtime_lock(json.loads((BASE/'solana-rebuild/runtime-lock.json').read_text()))
    if DEPS.is_dir():sys.path.insert(0,str(DEPS))
    from solders.litesvm import LiteSVM
    from solders.pubkey import Pubkey
    from solders.keypair import Keypair
    from solders.instruction import Instruction,AccountMeta
    from solders.transaction import Transaction
    from solders.account import Account
    from solders.clock import Clock
    return LiteSVM,Pubkey,Keypair,Instruction,AccountMeta,Transaction,Account,Clock


def rpc_read(endpoint,method,params,*,timeout=45,allow_redirects=True):
    require(method in READ_METHODS,'rpc-write-or-unsupported-method')
    request={'jsonrpc':'2.0','id':1,'method':method,'params':params}
    started=datetime.datetime.now(datetime.timezone.utc).isoformat()
    open_request = urllib.request.urlopen
    if not allow_redirects:
        from joint_quote_window import NoRedirect

        open_request = urllib.request.build_opener(NoRedirect()).open
    with open_request(urllib.request.Request(endpoint,data=json.dumps(request).encode(),headers={'Content-Type':'application/json','User-Agent':'XONE-public-native-bank/1.0'}),timeout=timeout) as response:
        raw=response.read(MAX_RPC_RESPONSE_BYTES+1);require(len(raw)<=MAX_RPC_RESPONSE_BYTES,'rpc-response-budget')
        return {'endpoint':endpoint,'method':method,'params':params,'observed_at':started,'http_status':response.status,'raw_response_sha256':digest(raw),'raw_response_base64':base64.b64encode(raw).decode(),'response':json.loads(raw)}


def verify_rpc_record(record):
    raw=base64.b64decode(record['raw_response_base64'],validate=True)
    require(len(raw) <= MAX_RPC_RESPONSE_BYTES, 'rpc-response-budget')
    require(digest(raw)==record['raw_response_sha256'],'rpc-raw-response-hash')
    require(canonical_json_digest(json.loads(raw)) == canonical_json_digest(record['response']),
            'rpc-parsed-response-substitution')
    return record


def account_bytes(account):
    require(account['data'][1]=='base64','account-encoding')
    return base64.b64decode(account['data'][0],validate=True)


def decode_token_account(account):
    require(account['owner']==TOKEN and account['executable'] is False,'original-spl-token-account-owner')
    raw=account_bytes(account);require(len(raw)==165 and raw[108]==1,'initialized-classic-spl-account')
    return {'mint':b58encode(raw[:32]),'owner':b58encode(raw[32:64]),'amount':struct.unpack_from('<Q',raw,64)[0]}


def decode_clock(data):
    require(len(data)==40,'clock-layout')
    return dict(zip(['slot','epoch_start_timestamp','epoch','leader_schedule_epoch','unix_timestamp'],struct.unpack('<QqQQq',data)))


def parse_pool(protocol,address,account):
    raw=account_bytes(account)
    def key(offset):return b58encode(raw[offset:offset+32])
    result={'protocol':protocol,'pool':address}
    require(raw[:8]==hashlib.sha256(('account:'+('Whirlpool' if protocol=='orca-whirlpools' else 'PoolState')).encode()).digest()[:8],'pool-discriminator')
    if protocol=='raydium-cpmm':
        require(len(raw)>=333,'cpmm-pool-layout')
        result.update(config=key(8),vault_a=key(72),vault_b=key(104),mint_a=key(168),mint_b=key(200),token_program_a=key(232),token_program_b=key(264),observation=key(296))
    elif protocol=='raydium-clmm':
        require(len(raw)>=273,'clmm-pool-layout')
        result.update(config=key(9),vault_a=key(137),vault_b=key(169),mint_a=key(73),mint_b=key(105),observation=key(201),tick_spacing=struct.unpack_from('<H',raw,235)[0],tick_current=struct.unpack_from('<i',raw,269)[0],sqrt_price=int.from_bytes(raw[253:269],'little'))
    elif protocol=='orca-whirlpools':
        require(len(raw)>=245,'orca-pool-layout')
        result.update(config=key(8),vault_a=key(133),vault_b=key(213),mint_a=key(101),mint_b=key(181),tick_spacing=struct.unpack_from('<H',raw,41)[0],tick_current=struct.unpack_from('<i',raw,81)[0],sqrt_price=int.from_bytes(raw[65:81],'little'))
    else:raise VerificationError('unsupported-pool-protocol')
    return result


def pool_extra_keys(pool,program):
    protocol=pool['protocol'];keys={}
    if protocol=='raydium-cpmm':keys['authority']=pda([b'vault_and_lp_mint_auth_seed'],program)
    else:
        count=60 if protocol=='raydium-clmm' else 88;spacing=pool['tick_spacing'];require(spacing>0,'tick-spacing')
        start=pool['tick_current']//(count*spacing)*(count*spacing)
        ticks=[]
        # Both directions are captured so discovery drift cannot silently select
        # a tick-array address inferred from a different RPC bank.
        for n in range(-3,4):
            value=start+n*count*spacing
            if -887272<=value<=887272:
                seed=struct.pack('>i',value) if protocol=='raydium-clmm' else str(value).encode()
                ticks.append({'start':value,'address':pda([b'tick_array',b58decode(pool['pool']),seed],program)})
        keys['tick_arrays']=ticks
        if protocol=='raydium-clmm':keys['bitmap']=pda([b'pool_tick_array_bitmap_extension',b58decode(pool['pool'])],program)
        else:keys['observation']=pda([b'oracle',b58decode(pool['pool'])],program)
    return keys


def reference(path):
    path=path.resolve();raw=path.read_bytes();return {'path':str(path.relative_to(ROOT)),'sha256':digest(raw),'bytes':len(raw)}


def load_reference(ref):
    path=(ROOT/ref['path']).resolve();require(path.is_relative_to(ROOT),'evidence-outside-workspace')
    raw=path.read_bytes();require(digest(raw)==ref['sha256'],'evidence-file-hash')
    return json.loads(raw)


def capture(protocol,pool_address,output,endpoint,*,catalog=CATALOG):
    require(len(b58decode(pool_address))==32,'pool-public-key');require(not output.exists(),'capture-destination-exists');output.mkdir(parents=True)
    row=next(r for r in json.loads(catalog.read_text())['deployments'] if r['protocol']==protocol)
    genesis=rpc_read(endpoint,'getGenesisHash',[]);(output/'genesis.json').write_text(json.dumps(genesis,indent=2)+'\n');require(genesis['response'].get('result')==GENESIS,'mainnet-genesis')
    discovery=rpc_read(endpoint,'getMultipleAccounts',[[pool_address,TOKEN,MEMO],{'encoding':'base64','commitment':'finalized'}])
    (output/'discovery.json').write_text(json.dumps(discovery,indent=2)+'\n');require('result' in discovery['response'],'rpc-discovery-error:'+str(discovery['response'].get('error')));pool_account=discovery['response']['result']['value'][0];require(pool_account is not None and pool_account['owner']==row['address'],'pool-program-owner')
    parsed=parse_pool(protocol,pool_address,pool_account);extras=pool_extra_keys(parsed,row['address'])
    addresses=[row['address'],row['upgrade']['programdata'],pool_address,parsed['vault_a'],parsed['vault_b'],parsed['mint_a'],parsed['mint_b'],parsed['config'],TOKEN,TOKEN22,MEMO,CLOCK]
    addresses.extend([parsed['observation']] if 'observation' in parsed else [])
    for key,value in extras.items():
        if key=='tick_arrays':addresses.extend(x['address'] for x in value)
        else:addresses.append(value)
    for account in discovery['response']['result']['value'][1:]:
        if account and account['owner']==LOADER:
            raw=account_bytes(account)
            if len(raw)==36 and raw[:4]==struct.pack('<I',2):addresses.append(b58encode(raw[4:]))
    addresses=list(dict.fromkeys(addresses))
    snapshot=rpc_read(endpoint,'getMultipleAccounts',[addresses,{'encoding':'base64','commitment':'finalized'}]);(output/'accounts.json').write_text(json.dumps(snapshot,indent=2)+'\n');require('result' in snapshot['response'],'rpc-snapshot-error:'+str(snapshot['response'].get('error')));result=snapshot['response']['result'];current=result['value'][addresses.index(pool_address)]
    final_pool=parse_pool(protocol,pool_address,current)
    # The final snapshot is authoritative. Require the originally discovered
    # dependencies still agree; recapture when the pool moves across the range.
    require(all(parsed.get(k)==final_pool.get(k) for k in ['config','vault_a','vault_b','mint_a','mint_b']),'pool-dependency-drift')
    if 'tick_current' in final_pool:
        count=60 if protocol=='raydium-clmm' else 88
        final_start=final_pool['tick_current']//(count*final_pool['tick_spacing'])*(count*final_pool['tick_spacing'])
        require(final_start in [x['start'] for x in extras['tick_arrays']],'tick-array-discovery-drift')
    binding_row=copy.deepcopy(row);binding_row['anchor']['height']=result['context']['slot']
    pd_observation={'method':'getMultipleAccounts','params':[[row['address'],row['upgrade']['programdata']]],'response':{'result':{'context':result['context'],'value':result['value'][:2]}}}
    binding=bind_programdata(binding_row,pd_observation)
    block=rpc_read(endpoint,'getBlock',[result['context']['slot'],{'encoding':'json','transactionDetails':'none','rewards':False,'maxSupportedTransactionVersion':0,'commitment':'finalized'}]);(output/'block.json').write_text(json.dumps(block,indent=2)+'\n')
    manifest={'schema_version':1,'bank_kind':'rpc-account-snapshot-for-local-new-bank','historical_original_bank_verified':False,'catalog_row':row,'pool':final_pool,'extras':extras,'binding':binding,'accounts':reference(output/'accounts.json'),'genesis':reference(output/'genesis.json'),'discovery':reference(output/'discovery.json'),'block':reference(output/'block.json'),'state_authority':'one finalized getMultipleAccounts response; no snapshot bank hash or ledger ancestry proof'}
    (output/'sourcebank.json').write_text(json.dumps(manifest,indent=2)+'\n');return manifest


def validate_capture(manifest,*,catalog=CATALOG,reference_reader=None):
    read_reference = reference_reader or load_reference
    require(manifest.get('schema_version')==1 and manifest.get('bank_kind')=='rpc-account-snapshot-for-local-new-bank','native-sourcebank-required')
    require(verify_rpc_record(read_reference(manifest['genesis']))['response'].get('result')==GENESIS,'capture-genesis')
    snapshot=verify_rpc_record(read_reference(manifest['accounts']));result=snapshot['response']['result'];addresses=snapshot['params'][0];accounts=result['value']
    require(snapshot['method']=='getMultipleAccounts' and len(addresses)==len(accounts) and len(set(addresses))==len(addresses),'snapshot-address-inventory')
    # Authenticate the unmodified original catalog row, including ProgramData and
    # source payload identity. A fixture cannot substitute its own deployment.
    row=manifest['catalog_row'];trusted=next(r for r in json.loads(catalog.read_text())['deployments'] if r['id']==row['id'])
    require(all(row[k]==trusted[k] for k in ['id','chain','protocol','address','version','chain_key','genesis_hash','anchor','runtime','upgrade']),'catalog-row-substitution')
    require(addresses[:2]==[row['address'],row['upgrade']['programdata']],'snapshot-program-addresses')
    binding_row=copy.deepcopy(row);binding_row['anchor']['height']=result['context']['slot']
    binding=bind_programdata(binding_row,{'method':'getMultipleAccounts','params':[addresses[:2]],'response':{'result':{'context':result['context'],'value':accounts[:2]}}})
    require(binding==manifest['binding'],'snapshot-binding-substitution')
    mapping=dict(zip(addresses,accounts));pool=manifest['pool'];pool_account=mapping[pool['pool']]
    require(pool_account['owner']==row['address'],'snapshot-pool-owner')
    parsed=parse_pool(row['protocol'],pool['pool'],pool_account);require(parsed==pool,'snapshot-pool-decode')
    derived=pool_extra_keys(parsed,row['address']);extras=manifest['extras']
    if row['protocol']=='raydium-cpmm':require(extras==derived,'snapshot-authority-pda')
    else:
        for tick in extras['tick_arrays']:
            seed=struct.pack('>i',tick['start']) if row['protocol']=='raydium-clmm' else str(tick['start']).encode()
            require(tick['address']==pda([b'tick_array',b58decode(pool['pool']),seed],row['address']),'snapshot-tick-pda')
        for field in ('bitmap','observation'):
            if field in derived:require(extras[field]==derived[field],'snapshot-extra-pda')
    for label in ('a','b'):
        vault=decode_token_account(mapping[pool['vault_'+label]]);require(vault['mint']==pool['mint_'+label],'pool-vault-mint')
        require(mapping[pool['mint_'+label]]['owner']==TOKEN,'classic-token-mint-required')
    clock=decode_clock(account_bytes(mapping[CLOCK]));require(clock['slot']==result['context']['slot'],'snapshot-clock-bank-slot')
    return mapping,binding,clock


def program_payload(address,mapping,bank_slot):
    require(type(bank_slot) is int and bank_slot>=0,'native-program-bank-slot')
    require(address in mapping and mapping[address] is not None,'native-program-account-missing')
    program=mapping[address];require(program['executable'] is True,'native-program-executable')
    raw=account_bytes(program)
    if program['owner']==LOADER:
        require(len(raw)==36 and raw[:4]==(2).to_bytes(4,'little'),'native-program-upgrade-header')
        pd=b58encode(raw[4:]);require(pd==programdata_pda(address),'native-programdata-PDA-pointer')
        require(pd in mapping and mapping[pd] is not None,'native-programdata-missing')
        account=mapping[pd];require(account['owner']==LOADER and account['executable'] is False,'native-programdata-owner-executable')
        data=account_bytes(account);require(len(data)>45 and data[:4]==(3).to_bytes(4,'little') and data[12] in (0,1),'native-programdata-state')
        require(int.from_bytes(data[4:12],'little')<=bank_slot,'native-programdata-upgrade-after-bank')
        payload=data[45:]
    else:
        require(program['owner']=='BPFLoader2111111111111111111111111111111111','native-immutable-loader-owner')
        payload=raw
    inspect_elf(payload)
    return payload


def run_native(manifest,amount=1000000,*,minimum_amount_out=1,a_to_b=True,exact_out=None,catalog=CATALOG):
    mapping,binding,clock=validate_capture(manifest,catalog=catalog)
    return run_native_accounts(manifest, mapping, binding, clock, amount=amount,
                               minimum_amount_out=minimum_amount_out, a_to_b=a_to_b, exact_out=exact_out)


def run_native_accounts(manifest, mapping, binding, clock, *, amount, minimum_amount_out, a_to_b,
                        exact_out, archived=False):
    max_amount = 2**64 - 1 if archived else 1000000000
    require(type(amount) is int and 0 < amount <= max_amount, 'controlled-swap-amount')
    require(type(minimum_amount_out) is int and 0<=minimum_amount_out<2**64,'controlled-minimum-output-u64')
    require(exact_out is None or (type(exact_out) is int and 0<exact_out<2**64),'controlled-exact-output-u64')
    require(not archived or exact_out is not None or minimum_amount_out < 2**64 - 1,
            'historical-native-negative-control-width')
    is_exact_in = exact_out is None
    LiteSVM,Pubkey,Keypair,Instruction,AccountMeta,Transaction,Account,Clock=native_imports()
    svm=LiteSVM().with_mainnet_features();row=manifest['catalog_row'];pid=Pubkey.from_string(row['address']);pool=manifest['pool'];extras=manifest['extras'];protocol=row['protocol']
    if archived:
        from solders.compute_budget import ComputeBudget
        compute_budget = ComputeBudget(True)
        compute_budget.compute_unit_limit = 1_400_000
        svm = svm.with_compute_budget(compute_budget)
    payload=account_bytes(mapping[row['upgrade']['programdata']])[45:]
    svm.add_program_with_loader(pid,payload,Pubkey.from_string(LOADER))
    loaded=[{'program':str(pid),'payload_sha256':digest(payload),'payload_bytes':len(payload),'loader':LOADER,'upgrade_slot':binding['upgrade_slot']}]
    # Replace LiteSVM's bundled implementations with the captured programs.
    programs = (TOKEN,)
    if not archived or protocol == 'raydium-clmm':
        programs += (MEMO,)
    if archived and protocol == 'raydium-clmm':
        programs += (TOKEN22,)
    for address in programs:
        code=program_payload(address,mapping,binding['observed_context_slot']);a=mapping[address]
        svm.add_program_with_loader(Pubkey.from_string(address),code,Pubkey.from_string(a['owner']))
        loaded.append({'program':address,'payload_sha256':digest(code),'payload_bytes':len(code),'loader':a['owner']})
    for address,a in mapping.items():
        if a is not None:svm.set_account(Pubkey.from_string(address),Account(a['lamports'],account_bytes(a),Pubkey.from_string(a['owner']),a['executable'],a['rentEpoch']))
    svm.set_clock(Clock(**clock))
    payer=Keypair.from_seed(hashlib.sha256(b'R01-public-native-bank-payer').digest());recipient=Pubkey.from_bytes(hashlib.sha256(b'R01-distinct-net-recipient').digest())
    svm.airdrop(payer.pubkey(),10000000000)
    user_in=Pubkey.from_bytes(hashlib.sha256((row['id']+'-input').encode()).digest())
    user_out=Pubkey.from_bytes(hashlib.sha256((row['id']+'-recipient').encode()).digest())
    side_in, side_out = ('a', 'b') if a_to_b else ('b', 'a')
    mint_in, mint_out = pool['mint_'+side_in], pool['mint_'+side_out]
    vault_in, vault_out = pool['vault_'+side_in], pool['vault_'+side_out]
    tick_direction = -1 if a_to_b else 1
    overrides=[]
    source_funding = amount if archived else 1000000000
    for address,mint,owner,quantity in [(user_in,mint_in,payer.pubkey(),source_funding),(user_out,mint_out,recipient,7)]:
        raw=bytearray(165);raw[:32]=b58decode(mint);raw[32:64]=bytes(owner);struct.pack_into('<Q',raw,64,quantity);raw[108]=1;rent=svm.minimum_balance_for_rent_exemption(165);lamports=rent
        if mint==WSOL:struct.pack_into('<IQ',raw,109,1,rent);lamports+=quantity
        require(lamports < 2**64, 'controlled-funding-lamports')
        a=Account(lamports,bytes(raw),Pubkey.from_string(TOKEN),False,0);svm.set_account(address,a)
        overrides.append({'address':str(address),'purpose':'synthetic-local-input-funding' if address==user_in else 'distinct-recipient-token-account','account':json.loads(a.to_json())})
    def meta(key,writable=False,signer=False):return AccountMeta(Pubkey.from_string(str(key)),signer,writable)
    if protocol=='raydium-cpmm':
        metas=[meta(payer.pubkey(),True,True),meta(extras['authority']),meta(pool['config']),meta(pool['pool'],True),meta(user_in,True),meta(user_out,True),meta(vault_in,True),meta(vault_out,True),meta(TOKEN),meta(TOKEN),meta(mint_in),meta(mint_out),meta(pool['observation'],True)]
        instruction_name = 'swap_base_input' if is_exact_in else 'swap_base_output'
    elif protocol=='raydium-clmm':
        metas=[meta(payer.pubkey(),True,True),meta(pool['config']),meta(pool['pool'],True),meta(user_in,True),meta(user_out,True),meta(vault_in,True),meta(vault_out,True),meta(pool['observation'],True),meta(TOKEN),meta(TOKEN22),meta(MEMO),meta(mint_in),meta(mint_out)]
        if extras.get('bitmap'):
            metas.append(meta(extras['bitmap'], True))
        if archived:
            metas.extend(meta(address, True) for address in extras['swap_tick_arrays'])
        else:
            count=60*pool['tick_spacing'];start=pool['tick_current']//count*count;ticks={x['start']:x['address'] for x in extras['tick_arrays']}
            for n in range(3):
                address = ticks.get(start + n * count * tick_direction)
                if address is not None and mapping.get(address) is not None:
                    metas.append(meta(address, True))
        instruction_name='swap_v2'
    else:
        count=88*pool['tick_spacing'];start=pool['tick_current']//count*count;ticks={x['start']:x['address'] for x in extras['tick_arrays']}
        user_a, user_b = (user_in, user_out) if a_to_b else (user_out, user_in)
        metas=[meta(TOKEN),meta(payer.pubkey(),False,True),meta(pool['pool'],True),meta(user_a,True),meta(pool['vault_a'],True),meta(user_b,True),meta(pool['vault_b'],True)]
        first = (pool['tick_current'] + pool['tick_spacing']) // count * count if not a_to_b else start
        metas.extend(meta(ticks[first+n*count*tick_direction],True) for n in range(3));metas.append(meta(extras['observation'],True));instruction_name='swap'
    discriminator=hashlib.sha256(('global:'+instruction_name).encode()).digest()[:8]
    def get_state(address):
        a=svm.get_account(Pubkey.from_string(str(address)));require(a is not None,'native-account-missing');return {'lamports':a.lamports,'owner':str(a.owner),'executable':a.executable,'rentEpoch':a.rent_epoch,'data':[base64.b64encode(a.data).decode(),'base64']}
    tracked_accounts = (user_in, user_out, vault_in, vault_out, pool['pool'])
    before={str(key):get_state(key) for key in tracked_accounts};cases=[]
    thresholds = (2**64 - 1, minimum_amount_out) if is_exact_in else (0, amount)
    if archived:
        thresholds = (minimum_amount_out + 1, minimum_amount_out) if is_exact_in else (amount - 1, amount)
    for label, threshold in zip(('negative-slippage', 'success'), thresholds):
        if is_exact_in:
            args = (amount, threshold)
        elif protocol == 'raydium-cpmm':
            args = (threshold, exact_out)
        else:
            args = (exact_out, threshold)
        data = discriminator + struct.pack('<QQ', *args)
        if protocol=='raydium-clmm':
            limit = 4295048017 if a_to_b else 79226673521066979257578248090
            data += limit.to_bytes(16, 'little') + bytes((is_exact_in,))
        elif protocol=='orca-whirlpools':
            limit = 4295048016 if a_to_b else 79226673515401279992447579055
            data += limit.to_bytes(16, 'little') + bytes((is_exact_in, a_to_b))
        ix=Instruction(pid,data,metas);tx=Transaction.new_signed_with_payer([ix],payer.pubkey(),[payer],svm.latest_blockhash());result=svm.send_transaction(tx);raw=json.loads(result.to_json());after={str(key):get_state(key) for key in tracked_accounts}
        success='err' not in raw
        delta=token_delta(decode_token_account(before[str(user_out)]),decode_token_account(after[str(user_out)]),mint_out,str(recipient))
        case={'case':label,'instruction':instruction_name,'instruction_data_base64':base64.b64encode(data).decode(),'accounts':[{'address':str(m.pubkey),'signer':m.is_signer,'writable':m.is_writable} for m in metas],'transaction_base64':base64.b64encode(bytes(tx)).decode(),'native_result':raw,'success':success,'net_recipient_raw_delta':delta,'before':before,'after':after,'all_tracked_accounts_unchanged':before==after}
        cases.append(case)
        if label=='negative-slippage':
            errors = {'raydium-cpmm': (6005, 6005), 'raydium-clmm': (6018, 6019), 'orca-whirlpools': (6036, 6037)}
            expected = errors[protocol][0 if is_exact_in else 1]
            require(not success and before==after and raw.get('err')=={'InstructionError':[0,{'Custom':expected}]},
                    f'native-slippage-negative-control-failed:{raw.get("err")}')
    successful=cases[1]['success'] and cases[1]['net_recipient_raw_delta']>0
    if successful:
        final=cases[1]['after'];net=cases[1]['net_recipient_raw_delta']
        spent = amount
        if not is_exact_in:
            spent = -token_delta(decode_token_account(before[str(user_in)]),
                                 decode_token_account(final[str(user_in)]), mint_in, str(payer.pubkey()))
            require(0 < spent <= amount and net == exact_out, 'native-exact-out-amount')
            cases[1]['required_input_raw'] = spent
        for address,mint,owner,expected_delta in [(str(user_in),mint_in,str(payer.pubkey()),-spent),(vault_in,mint_in,decode_token_account(before[vault_in])['owner'],spent),(vault_out,mint_out,decode_token_account(before[vault_out])['owner'],-net)]:
            require(token_delta(decode_token_account(before[address]),decode_token_account(final[address]),mint,owner)==expected_delta,'native-token-conservation')
    # Require the real token program was invoked by the actual pool program.
    logs=cases[1]['native_result'].get('logs',[])
    cpi=any(f'Program {TOKEN} invoke [2]' in x for x in logs)
    library=next((DEPS/'solders').glob('*.so'))
    scope = ('actual deployed SBF and original classic SPL token in a controlled local bank using owner-archived accounts'
             if archived else 'actual deployed SBF and original classic SPL token in a controlled local bank using one public RPC account snapshot')
    return {'schema_version':1,'bank_kind':'local-new-native-LiteSVM-bank','historical_original_bank_verified':False,'consensus_bank_hash_verified':False,'binding':binding,'sourcebank_manifest_sha256':digest(json.dumps(manifest,sort_keys=True,separators=(',',':')).encode()),'clock':clock,'native_library':reference(library),'runtime_feature_policy':'solders 0.29.0 LiteSVM mainnet_feature_set; not historical feature reconstruction','loaded_programs':loaded,'payer':str(payer.pubkey()),'recipient':str(recipient),'recipient_is_distinct_from_payer':recipient!=payer.pubkey(),'local_overrides':overrides,'local_payer_funding_lamports':10000000000,'cases':cases,'original_token_cpi_observed':cpi,'controlled_net_recipient_verified':bool(successful and cpi),'qualification_scope':scope}


def execution_quantities(manifest,execution):
    """Read distinct token quantities from actual raw before/after accounts.

    Pool gross here means output vault debit after pool trade/creator fees,
    before a possible SPL transfer fee or any chain/gas cost conversion.
    These fixtures use original classic SPL tokens; no chain-fee model is used.
    """
    case=execution['cases'][1];require(case['success'] is True and 'err' not in case['native_result'],'successful-native-case-required-for-output-quantities')
    pool=manifest['pool'];before=case['before'];after=case['after']
    a=decode_token_account(before[pool['vault_b']]);b=decode_token_account(after[pool['vault_b']])
    gross=-token_delta(a,b,pool['mint_b'],a['owner'])
    recipients=[]
    for address,account in before.items():
        if len(account_bytes(account))!=165 or account['owner']!=TOKEN:continue
        parsed=decode_token_account(account)
        if parsed['mint']==pool['mint_b'] and parsed['owner']==execution['recipient']:recipients.append(address)
    require(len(recipients)==1,'native-recipient-account-identity')
    address=recipients[0];received=token_delta(decode_token_account(before[address]),decode_token_account(after[address]),pool['mint_b'],execution['recipient'])
    require(gross>=0 and received>=0,'native-output-direction')
    return {'pool_gross':gross,'recipient_token_delta':received,'after_chain_fees':None,'mint':pool['mint_b'],'unit':'token-base-units','recipient_token_account':address,'quantity_basis':{'pool_gross':'pool_output_vault_debit_after_pool_fees_before_transfer_or_chain_fees','recipient_token_delta':'actual_recipient_token_account_after_minus_before','after_chain_fees':'unavailable_no_chain_fee_conversion_model'}}


def replay_selected_quantities(manifest,selection,*,catalog=CATALOG):
    """Finite test ABI projection of a normal Router Plan's selected quantities.

    This does not supply or claim a production Router Solana transaction adapter.
    The existing test encoder creates the same program-specific swap instruction
    as the reference replay, with the selected amount and exact minimum output.
    """
    _,binding,_=validate_capture(manifest,catalog=catalog);pool=manifest['pool'];row=manifest['catalog_row']
    block=verify_rpc_record(load_reference(manifest['block']))['response']['result']
    expected={'pool':pool['pool'],'program':row['address'],'programdata':row['upgrade']['programdata'],'upgrade_slot':row['upgrade']['slot'],'full_payload_sha256':row['runtime']['sha256'],'sourcebank_slot':binding['observed_context_slot'],'blockhash':block['blockhash'],'mint_in':pool['mint_a'],'mint_out':pool['mint_b'],'zero_for_one':True}
    require(all(selection.get(k)==v for k,v in expected.items()),'selected-plan-fixed-deployment-or-bank-mismatch')
    _,Pubkey,Keypair,*_=native_imports()
    payer=str(Keypair.from_seed(hashlib.sha256(b'R01-public-native-bank-payer').digest()).pubkey());recipient=str(Pubkey.from_bytes(hashlib.sha256(b'R01-distinct-net-recipient').digest()))
    require(selection.get('caller')==payer and selection.get('recipient')==recipient,'selected-plan-actor-mismatch')
    require(selection.get('production_instruction_provided') is False,'test-ABI-projection-authority-required')
    replay=run_native(manifest,amount=selection['amount_in'],minimum_amount_out=selection['minimum_amount_out'],catalog=catalog)
    case=replay['cases'][1];encoded=base64.b64decode(case['instruction_data_base64'],validate=True)
    require(int.from_bytes(encoded[8:16],'little')==selection['amount_in'] and int.from_bytes(encoded[16:24],'little')==selection['minimum_amount_out'],'selected-quantity-ABI-encoding')
    success=replay['controlled_net_recipient_verified']
    return {'schema_version':1,'selection':selection,'instruction_authority':'existing finite test harness ABI encoder; no production Router transaction adapter','selection_origin_authority':'caller-supplied; process harness separately binds actual normal Router cached Plan evidence','production_router_instruction_execution_verified':False,'production_execution_adapter_claimed':False,'selected_quantities_native_execution_succeeded':success,'quantities':execution_quantities(manifest,replay) if success else None,'execution':replay,'quantity_basis':['pool_gross','recipient_token_delta','after_chain_fees_unavailable'],'historical_original_bank_verified':False}


def verify_saved_execution(manifest,evidence,*,catalog=CATALOG):
    replay=run_native(manifest,catalog=catalog)
    require(replay==evidence,'saved-native-execution-does-not-match-fresh-replay')
    require(replay['controlled_net_recipient_verified'] and not replay['historical_original_bank_verified'],'native-qualification-scope')
    return {'verified':True,'authority':'fresh-offline-native-execution','controlled_net_recipient_verified':True,'historical_original_bank_verified':False,'evidence_sha256':digest(json.dumps(evidence,sort_keys=True,separators=(',',':')).encode())}


def archive_signature_params(slot, transaction_metadata=False):
    details = 'full' if transaction_metadata else 'signatures'
    return [slot, {'encoding': 'json', 'transactionDetails': details, 'rewards': False,
                   'commitment': 'finalized', 'maxSupportedTransactionVersion': 1}]


def native_receipt_witness(report):
    evidence = report.get('bank_evidence') if isinstance(report, dict) else None
    selected = evidence.get('selected') if isinstance(evidence, dict) else None
    witness = selected.get('native_transactions') if isinstance(selected, dict) else None
    if witness is None:
        return None
    require(isinstance(witness, dict), 'historical-bank-native-transaction-witness')
    receipt_digest = witness.get('ordered_receipts_sha256')
    details_digest = witness.get('ordered_receipt_details_sha256')
    if receipt_digest is None and details_digest is None:
        return None
    digests = [receipt_digest]
    if details_digest is not None:
        digests.append(details_digest)
    for digest_value in digests:
        require(isinstance(digest_value, str) and len(digest_value) == 64
                and all(char in '0123456789abcdef' for char in digest_value), 'historical-bank-native-receipt-witness')
    return witness


def native_witness_u64(value):
    require(type(value) is int and 0 <= value < (1 << 64), 'historical-bank-native-receipt-metadata')
    return value.to_bytes(8, 'big')


def rpc_native_receipt_digest(meta):
    checksum = hashlib.sha256(b'xone/solana/native-receipt-core-v1\0')
    checksum.update(native_witness_u64(meta.get('fee')))
    checksum.update(native_witness_u64(meta.get('computeUnitsConsumed')))
    cost = meta.get('costUnits')
    checksum.update(bytes([cost is not None]))
    if cost is not None:
        checksum.update(native_witness_u64(cost))
    error = meta['err']
    status = b''
    if error is not None:
        try:
            status = json.dumps(error, sort_keys=True, ensure_ascii=True, separators=(',', ':'),
                                allow_nan=False).encode('ascii')
        except ValueError as exc:
            raise VerificationError('historical-bank-native-receipt-status') from exc
    checksum.update(native_witness_u64(len(status)))
    checksum.update(status)
    pre, post = meta.get('preBalances'), meta.get('postBalances')
    require(isinstance(pre, list) and isinstance(post, list) and len(pre) == len(post) <= 256,
            'historical-bank-native-receipt-metadata')
    for balances in (pre, post):
        checksum.update(native_witness_u64(len(balances)))
        for balance in balances:
            checksum.update(native_witness_u64(balance))
    return checksum.digest()


def rpc_native_receipt_details_digest(meta):
    checksum = hashlib.sha256(b'xone/solana/native-receipt-details-v1\0')
    label = 'historical-bank-native-receipt-details'

    def count(value):
        checksum.update(native_witness_u64(value))

    def framed(value):
        count(len(value))
        checksum.update(value)

    def byte(value):
        require(type(value) is int and 0 <= value < 256, label)
        checksum.update(bytes([value]))

    def pubkey(value):
        require(isinstance(value, str) and 0 < len(value) <= 44, label)
        key = b58decode(value)
        require(len(key) == 32, label)
        return key

    require(meta.get('rewards') in (None, []), label)
    groups = meta.get('innerInstructions')
    byte(int(groups is not None))
    if groups is not None:
        require(isinstance(groups, list), label)
        count(len(groups))
        for group in groups:
            require(isinstance(group, dict) and isinstance(group.get('instructions'), list)
                    and group['instructions'], label)
            byte(group.get('index'))
            count(len(group['instructions']))
            for instruction in group['instructions']:
                require(isinstance(instruction, dict), label)
                byte(instruction.get('programIdIndex'))
                accounts = instruction.get('accounts')
                data = instruction.get('data')
                require(isinstance(accounts, list) and isinstance(data, str)
                        and all(type(index) is int and 0 <= index < 256 for index in accounts), label)
                framed(bytes(accounts))
                framed(b58decode(data) if data else b'')
                stack = instruction.get('stackHeight')
                require(type(stack) is int and 0 <= stack < (1 << 32), label)
                byte(1)
                checksum.update(stack.to_bytes(4, 'big'))

    logs = meta.get('logMessages')
    byte(int(logs is not None))
    if logs is not None:
        require(isinstance(logs, list) and all(isinstance(line, str) for line in logs), label)
        count(len(logs))
        for line in logs:
            framed(line.encode('utf-8'))

    for name in ('preTokenBalances', 'postTokenBalances'):
        balances = meta.get(name)
        require(isinstance(balances, list), label)
        count(len(balances))
        for balance in balances:
            require(isinstance(balance, dict), label)
            byte(balance.get('accountIndex'))
            for field in ('mint', 'owner', 'programId'):
                address = balance.get(field)
                pubkey(address)
                framed(address.encode('utf-8'))
            token_amount = balance.get('uiTokenAmount')
            require(isinstance(token_amount, dict), label)
            byte(token_amount.get('decimals'))
            amount = token_amount.get('amount')
            require(isinstance(amount, str) and 0 < len(amount) <= 20 and amount.isascii()
                    and amount.isdecimal() and (amount == '0' or amount[0] != '0')
                    and int(amount) < (1 << 64), label)
            framed(amount.encode('utf-8'))

    loaded = meta.get('loadedAddresses')
    require(isinstance(loaded, dict), label)
    for role in ('writable', 'readonly'):
        addresses = loaded.get(role)
        require(isinstance(addresses, list), label)
        count(len(addresses))
        for address in addresses:
            checksum.update(pubkey(address))

    returned = meta.get('returnData')
    byte(int(returned is not None))
    if returned is not None:
        require(isinstance(returned, dict), label)
        checksum.update(pubkey(returned.get('programId')))
        data = returned.get('data')
        require(isinstance(data, list) and len(data) == 2 and isinstance(data[0], str) and data[1] == 'base64', label)
        framed(base64.b64decode(data[0], validate=True))
    return checksum.digest()


def frozen_bank_transaction_hasher(domain, slot, bank_id, blockhash, count):
    checksum = hashlib.sha256(domain)
    raw_hash = blockhash.encode('utf-8')
    for value in (slot, bank_id, len(raw_hash)):
        checksum.update(native_witness_u64(value))
    checksum.update(raw_hash)
    checksum.update(native_witness_u64(count))
    return checksum


def rpc_transaction_projection_sha256(signed, meta, version):
    checksum = hashlib.sha256(b'XONE-SOLANA-TRANSACTION-PROJECTION-V5\0')
    label = 'historical-bank-witness-transaction-projection'

    def integer(value):
        require(type(value) is int and 0 <= value < (1 << 64), label)
        checksum.update(value.to_bytes(8, 'little'))

    def framed(data):
        integer(len(data))
        checksum.update(data)

    def addresses(values, width):
        require(isinstance(values, list), label)
        integer(len(values))
        for value in values:
            require(isinstance(value, str), label)
            raw = b58decode(value)
            require(len(raw) == width, label)
            framed(raw)

    def indexes(values):
        require(isinstance(values, list)
                and all(type(index) is int and 0 <= index < 256 for index in values), label)
        framed(bytes(values))

    def instructions(values, *, inner=False):
        require(isinstance(values, list), label)
        integer(len(values))
        for instruction in values:
            require(isinstance(instruction, dict), label)
            integer(instruction.get('programIdIndex'))
            accounts, data = instruction.get('accounts'), instruction.get('data')
            require(isinstance(data, str), label)
            indexes(accounts)
            framed(b58decode(data) if data else b'')
            if inner:
                height = instruction.get('stackHeight')
                checksum.update(bytes([height is not None]))
                if height is not None:
                    integer(height)

    require(version == 'legacy' or type(version) is int and version in (0, 1), label)
    checksum.update(bytes([0 if version == 'legacy' else version + 1]))
    message = signed['message']
    config = message.get('transactionConfig')
    if version == 1:
        fields = ('priorityFee', 'computeUnitLimit', 'loadedAccountsDataSizeLimit', 'heapSize')
        require(isinstance(config, dict) and set(config).issubset(fields), label)
        for index, name in enumerate(fields):
            value = config.get(name)
            checksum.update(bytes([value is not None]))
            if value is not None:
                require(index == 0 or type(value) is int and value < (1 << 32), label)
                integer(value)
    else:
        require(config is None, label)
    loaded = meta.get('loadedAddresses')
    if loaded is None:
        loaded = {}
    require(isinstance(loaded, dict), label)
    addresses(signed['signatures'], 64)
    addresses(message.get('accountKeys'), 32)
    addresses(loaded.get('writable', []), 32)
    addresses(loaded.get('readonly', []), 32)
    blockhash = message.get('recentBlockhash')
    require(isinstance(blockhash, str), label)
    recent = b58decode(blockhash)
    require(len(recent) == 32, label)
    framed(recent)
    header = message.get('header')
    require(isinstance(header, dict), label)
    for field in ('numRequiredSignatures', 'numReadonlySignedAccounts', 'numReadonlyUnsignedAccounts'):
        integer(header.get(field))
    lookups = message.get('addressTableLookups')
    if lookups is None:
        lookups = []
    require(isinstance(lookups, list), label)
    integer(len(lookups))
    for lookup in lookups:
        require(isinstance(lookup, dict) and isinstance(lookup.get('accountKey'), str), label)
        table = b58decode(lookup['accountKey'])
        require(len(table) == 32, label)
        framed(table)
        indexes(lookup.get('writableIndexes'))
        indexes(lookup.get('readonlyIndexes'))
    instructions(message['instructions'])
    inner = meta.get('innerInstructions') or []
    integer(len(inner))
    for group in inner:
        integer(group.get('index'))
        instructions(group['instructions'], inner=True)
    for field in ('preBalances', 'postBalances'):
        balances = meta.get(field)
        require(isinstance(balances, list) and len(balances) <= 256, label)
        integer(len(balances))
        for balance in balances:
            integer(balance)
    for field in ('preTokenBalances', 'postTokenBalances'):
        balances = meta.get(field)
        if balances is None:
            balances = []
        require(isinstance(balances, list), label)
        integer(len(balances))
        for balance in balances:
            require(isinstance(balance, dict), label)
            integer(balance.get('accountIndex'))
            for name in ('mint', 'owner', 'programId'):
                address = balance.get(name)
                if address is None and name != 'mint':
                    address = ''
                require(isinstance(address, str)
                        and (address == '' and name != 'mint' or len(b58decode(address)) == 32), label)
                framed(address.encode('ascii'))
            amount = balance.get('uiTokenAmount')
            require(isinstance(amount, dict), label)
            integer(amount.get('decimals'))
            raw = amount.get('amount')
            require(isinstance(raw, str) and 0 < len(raw) <= 20
                    and raw.isascii() and raw.isdecimal() and str(int(raw)) == raw
                    and int(raw) < (1 << 64), label)
            framed(raw.encode('ascii'))
    logs = meta.get('logMessages')
    if logs is None:
        logs = []
    require(isinstance(logs, list) and all(isinstance(line, str) for line in logs), label)
    integer(len(logs))
    for line in logs:
        framed(line.encode('utf-8'))
    returned = meta.get('returnData')
    checksum.update(bytes([returned is not None]))
    if returned is not None:
        require(isinstance(returned, dict) and isinstance(returned.get('programId'), str), label)
        program = b58decode(returned['programId'])
        data = returned.get('data')
        require(len(program) == 32 and isinstance(data, list) and len(data) == 2
                and isinstance(data[0], str) and data[1] == 'base64', label)
        framed(program)
        framed(base64.b64decode(data[0], validate=True))
    return checksum.hexdigest()


def owner_bank_at_pin(report, checksum, chain, slot, blockhash):
    require(isinstance(report, dict) and report.get('scope') == 'offline-native-wal-segment'
            and report.get('evidence_only') is True
            and report.get('checksum') == checksum and report.get('chain') == chain, 'historical-bank-owner-segment')
    evidence = report.get('bank_evidence')
    catalog = report.get('catalog_identity')
    require(isinstance(evidence, dict) and canonical_json_digest(evidence) == report.get('bank_evidence_sha256')
            and evidence.get('archive_checksum') == checksum
            and isinstance(catalog, str) and len(catalog) == 64
            and evidence.get('catalog_identity') == catalog, 'historical-bank-evidence-binding')
    selected = evidence.get('selected')
    require(isinstance(selected, dict), 'historical-bank-scope')
    ref = selected.get('block')
    bank = selected.get('bank')
    require(isinstance(ref, dict) and (ref.get('chain_key'), ref.get('number_or_slot'), ref.get('hash')) == (chain, slot, blockhash)
            and isinstance(bank, dict) and bank.get('slot') == slot and selected.get('pools') and selected.get('accounts'),
            'historical-bank-scope')
    return evidence, selected, ref


def verify_archived_bank_witness(report, checksum, chain, slot, blockhash, genesis_record, block_record,
                                 *, transaction_metadata=False):
    evidence, selected, ref = owner_bank_at_pin(report, checksum, chain, slot, blockhash)
    native_witness = native_receipt_witness(report)
    transaction_metadata = transaction_metadata or native_witness is not None
    for record, method, expected in [(genesis_record, 'getGenesisHash', []),
                                     (block_record, 'getBlock', archive_signature_params(slot, transaction_metadata))]:
        verify_rpc_record(record)
        require(record['method'] == method and record['params'] == expected and record['http_status'] == 200
                and record['response'].get('id') == 1 and record['response'].get('jsonrpc') == '2.0'
                and record['response'].get('error') is None, 'historical-bank-witness-request')
    require(genesis_record['response']['result'] == evidence['genesis_hash'], 'historical-bank-witness-genesis')
    witness = block_record['response']['result']
    require(isinstance(witness, dict) and type(witness.get('blockTime')) is int
            and witness['blockhash'] == blockhash and witness['previousBlockhash'] == ref['parent_hash']
            and witness['parentSlot'] == selected['parent_bank']['slot']
            and witness['blockTime'] == ref['timestamp_ms'] // 1000, 'historical-bank-witness-header')
    height = selected.get('block_height')
    if height is not None:
        require(type(witness.get('blockHeight')) is int and witness['blockHeight'] == height,
                'historical-bank-witness-block-height')
    transactions = selected['transactions']
    signatures = [transaction['signature'] for transaction in transactions]
    native_details = None
    if native_witness is not None:
        require(type(native_witness.get('transaction_count')) is int
                and native_witness['transaction_count'] == len(transactions),
                'historical-bank-native-transaction-count')
        bank_id = selected['bank'].get('bank_id')
        native_signatures = frozen_bank_transaction_hasher(
            b'xone/solana/frozen-bank-transactions-v1\0', slot, bank_id, blockhash, len(transactions))
        native_receipts = frozen_bank_transaction_hasher(
            b'xone/solana/frozen-bank-receipts-v1\0', slot, bank_id, blockhash, len(transactions))
        if native_witness.get('ordered_receipt_details_sha256') is not None:
            native_details = frozen_bank_transaction_hasher(
                b'xone/solana/frozen-bank-receipt-details-v1\0', slot, bank_id, blockhash, len(transactions))
    if transaction_metadata:
        witness_transactions = witness.get('transactions')
        require(isinstance(witness_transactions, list) and len(witness_transactions) == len(transactions),
                'historical-bank-witness-transaction-count')
        witness_signatures = []
        for archived, observed in zip(transactions, witness_transactions):
            require(isinstance(observed, dict), 'historical-bank-witness-transaction-metadata')
            signed = observed.get('transaction')
            meta = observed.get('meta')
            require(isinstance(signed, dict) and isinstance(signed.get('signatures'), list)
                    and signed['signatures'] and isinstance(meta, dict) and 'err' in meta,
                    'historical-bank-witness-transaction-metadata')
            message = signed.get('message')
            inner = meta.get('innerInstructions')
            if inner is None:
                inner = []
            require(isinstance(message, dict) and isinstance(message.get('instructions'), list)
                    and isinstance(inner, list)
                    and all(isinstance(group, dict) and isinstance(group.get('instructions'), list)
                            for group in inner)
                    and archived.get('instruction_count') == len(message['instructions'])
                    and archived.get('inner_instruction_count') == sum(len(group['instructions']) for group in inner),
                    'historical-bank-witness-instruction-count')
            require(archived.get('projection_sha256') == rpc_transaction_projection_sha256(
                        signed, meta, observed.get('version')),
                    'historical-bank-witness-transaction-projection')
            error = meta['err']
            require(error is None or isinstance(error, str) and bool(error)
                    or isinstance(error, dict) and len(error) == 1,
                    'historical-bank-witness-transaction-status')
            require('error' in archived and canonical_json_digest(archived['error']) == canonical_json_digest(error),
                    'historical-bank-witness-transaction-error')
            if 'status' in meta:
                expected_status = {'Ok': None} if error is None else {'Err': error}
                require(canonical_json_digest(meta['status']) == canonical_json_digest(expected_status),
                        'historical-bank-witness-transaction-status')
            require(type(archived.get('failed')) is bool and archived['failed'] == (meta['err'] is not None)
                    and type(meta.get('fee')) is int and meta['fee'] >= 0
                    and type(archived.get('fee_lamports')) is int
                    and meta['fee'] == archived['fee_lamports'],
                    'historical-bank-witness-transaction-metadata')
            for rpc_field, archive_field in (('computeUnitsConsumed', 'compute_units_consumed'),
                                             ('costUnits', 'cost_units')):
                units = meta.get(rpc_field)
                require(archive_field in archived
                        and (units is None or type(units) is int and 0 <= units < (1 << 64))
                        and type(units) is type(archived[archive_field])
                        and units == archived[archive_field],
                        'historical-bank-witness-transaction-metadata')
            signature = signed['signatures'][0]
            witness_signatures.append(signature)
            if native_witness is not None:
                raw_signature = b58decode(signature)
                native_signatures.update(raw_signature)
                native_receipts.update(raw_signature)
                native_receipts.update(rpc_native_receipt_digest(meta))
                if native_details is not None:
                    native_details.update(raw_signature)
                    native_details.update(rpc_native_receipt_details_digest(meta))
    else:
        witness_signatures = witness.get('signatures')
    require([transaction['index'] for transaction in transactions] == list(range(len(transactions)))
            and witness_signatures == signatures and len(signatures) == len(set(signatures)), 'historical-bank-witness-transactions')
    result = {'verified': True, 'scope': 'OWNER_ARCHIVED_BANK_WITH_FINALIZED_RPC_TRANSACTION_WITNESS',
              'bank_evidence_sha256': report['bank_evidence_sha256'], 'archive_checksum': checksum,
              'chain': chain, 'slot': slot, 'blockhash': blockhash, 'scope_hash': selected['scope_hash'],
              'pools': len(selected['pools']), 'scoped_accounts': len(selected['accounts']),
              'ordered_primary_signatures': len(signatures),
              'transaction_metadata_verified': transaction_metadata, 'evidence_only': True}
    if native_witness is not None:
        require(native_signatures.hexdigest() == native_witness.get('ordered_signatures_sha256'),
                'historical-bank-native-transaction-digest')
        receipts_sha256 = native_receipts.hexdigest()
        require(receipts_sha256 == native_witness['ordered_receipts_sha256'],
                'historical-bank-native-receipt-digest')
        result['ordered_receipts_sha256'] = receipts_sha256
    if native_details is not None:
        details_sha256 = native_details.hexdigest()
        require(details_sha256 == native_witness['ordered_receipt_details_sha256'],
                'historical-bank-native-receipt-details-digest')
        result['ordered_receipt_details_sha256'] = details_sha256
    return result


def read_replay_json(command, stage, maximum, timeout_seconds=45, *, output_type=dict):
    with tempfile.TemporaryFile() as output, tempfile.TemporaryFile() as diagnostics:
        try:
            completed = subprocess.run(command, stdout=output, stderr=diagnostics,
                                       timeout=timeout_seconds, check=False)
        except subprocess.TimeoutExpired as error:
            raise VerificationError(f'{stage}-timeout') from error
        except OSError as error:
            raise VerificationError(f'{stage}-launch') from error
        if completed.returncode != 0:
            diagnostics.seek(0)
            code = diagnostics.read(128).strip()
            if code and all(byte in b'ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_' for byte in code):
                raise VerificationError(code.decode('ascii'))
            raise VerificationError(f'{stage}-failed')
        output.seek(0)
        raw = output.read(maximum + 1)
        require(len(raw) <= maximum, f'{stage}-output-limit')
    try:
        report = json.loads(raw)
    except (UnicodeError, ValueError) as error:
        raise VerificationError(f'{stage}-output-json') from error
    require(isinstance(report, output_type), f'{stage}-output-shape')
    return report


def read_bounded_bytes(path, maximum, label, *, no_follow=False):
    try:
        flags = os.O_RDONLY | os.O_NONBLOCK | (os.O_NOFOLLOW if no_follow else 0)
        fd = os.open(path, flags)
        with os.fdopen(fd, 'rb') as source:
            metadata = os.fstat(source.fileno())
            require(stat.S_ISREG(metadata.st_mode) and metadata.st_size <= maximum, label + '-file')
            raw = source.read(maximum + 1)
    except OSError as error:
        raise VerificationError(label + '-file') from error
    require(len(raw) <= maximum, label + '-size')
    return raw


def read_bounded_json(path, maximum, label, *, expected_sha256=None, no_follow=False, unique_keys=False):
    raw = read_bounded_bytes(path, maximum, label, no_follow=no_follow)
    if expected_sha256 is not None:
        require(digest(raw) == expected_sha256, label + '-sha256')
    try:
        return json.loads(raw, object_pairs_hook=unique_object if unique_keys else None)
    except (UnicodeError, ValueError) as error:
        raise VerificationError(label + '-json') from error


def archived_quote_requests(path):
    requests = read_bounded_json(path, 256 << 10, 'historical-router-requests')
    require(isinstance(requests, list) and 1 <= len(requests) <= 16
            and all(isinstance(row, dict) for row in requests), 'historical-router-request-count')
    return requests


def audit_native_archive(auditor, config, segment, checksum, chain, slot, blockhash):
    command = [str(auditor.resolve()), '--verify-segment', '--config', str(config), '--chain', chain,
               '--segment', str(segment), '--checksum', checksum, '--bank', str(slot), '--blockhash', blockhash]
    return read_replay_json(command, 'historical-bank-auditor', MAX_OWNER_REPORT_BYTES)


def audit_native_archive_pair(auditor, config, directory, chain, first, second, *, scope_handoff=False):
    mode = '--verify-scope-handoff' if scope_handoff else '--verify-bank-pair'
    command = [str(auditor.resolve()), mode, '--config', str(config), '--chain', chain]
    for flag, pin in (('--first', first), ('--second', second)):
        segment = (directory / pin['segment']).resolve(strict=True)
        checksum, pin_chain, slot, blockhash = captured_bank_pin(pin)
        require(segment.is_relative_to(directory) and pin_chain == chain, 'native-capture-segment-path')
        command.extend((flag, str(segment), checksum, str(slot), blockhash))
    reports = read_replay_json(command, 'historical-bank-pair-auditor', 2 * MAX_OWNER_REPORT_BYTES + 4, 90,
                               output_type=list)
    require(len(reports) == 2 and all(isinstance(report, dict) for report in reports),
            'native-capture-audited-pair')
    return reports


def verify_native_archive(auditor, config, segment, checksum, chain, slot, blockhash, witness_endpoint,
                          *, transaction_metadata=False):
    report = audit_native_archive(auditor, config, segment, checksum, chain, slot, blockhash)
    return verify_native_report(report, checksum, chain, slot, blockhash, witness_endpoint,
                                transaction_metadata=transaction_metadata)


def verify_native_report(report, checksum, chain, slot, blockhash, witness_endpoint,
                         *, transaction_metadata=False, allow_witness_redirects=True):
    transaction_metadata = transaction_metadata or native_receipt_witness(report) is not None
    witness_options = {} if allow_witness_redirects else {'allow_redirects': False}
    genesis = rpc_read(witness_endpoint, 'getGenesisHash', [], timeout=15, **witness_options)
    block = rpc_read(witness_endpoint, 'getBlock', archive_signature_params(slot, transaction_metadata), timeout=20,
                     **witness_options)
    proof = verify_archived_bank_witness(report, checksum, chain, slot, blockhash, genesis, block,
                                         transaction_metadata=transaction_metadata)
    witness_fingerprint = digest(witness_endpoint.encode())
    for record in (genesis, block):
        record.pop('endpoint')
        record['endpoint_fingerprint'] = witness_fingerprint
    return {'verification': proof, 'owner_replay': report, 'rpc_witness': {'genesis': genesis, 'block': block}}


def archived_quote_amount(amount, label):
    require(isinstance(amount, str) and 0 < len(amount) <= 20
            and amount.isascii() and amount.isdecimal()
            and (amount == '0' or amount[0] != '0'), label)
    value = int(amount)
    require(value <= (1 << 64) - 1, label)
    return value


def replay_archived_quotes(binary, config, requests, verified, *, route_authority=None):
    proof = verified['verification']
    report = verified['owner_replay']
    selected = report['bank_evidence']['selected']
    request_rows = archived_quote_requests(requests)
    request_digest = canonical_json_digest(request_rows)
    with tempfile.TemporaryDirectory() as directory:
        owner_file = Path(directory) / 'owner-bank.json'
        owner_file.write_text(json.dumps(report, ensure_ascii=False, separators=(',', ':')), encoding='utf-8')
        request_file = Path(directory) / 'requests.json'
        request_file.write_text(json.dumps(request_rows, ensure_ascii=False, separators=(',', ':')), encoding='utf-8')
        command = [str(binary.resolve()), '--config', str(config), '--bank-report', str(owner_file),
                   '--archive-sha256', proof['archive_checksum'], '--evidence-sha256', proof['bank_evidence_sha256'],
                   '--requests', str(request_file)]
        if route_authority is not None:
            authority_file = Path(directory) / 'route-authority.json'
            authority_file.write_text(json.dumps(route_authority), encoding='utf-8')
            command.extend(['--route-authority', str(authority_file)])
        result = read_replay_json(command, 'historical-router-replay', 4 << 20,
                                  45 * len(request_rows))
    require(result.get('scope') == 'OFFLINE_ARCHIVED_SOLANA_BANK_AMOUNT_ESTIMATES'
            and result.get('evidence_only') is True and result.get('confers_readiness') is False
            and result.get('execution_supported') is False and result.get('archive_checksum') == proof['archive_checksum']
            and result.get('bank_evidence_sha256') == proof['bank_evidence_sha256']
            and result.get('catalog_identity') == report['catalog_identity']
            and result.get('block') == selected['block'] and result.get('scope_hash') == proof['scope_hash']
            and result.get('request_sha256') == request_digest,
            'historical-router-replay-binding')
    policy = result.get('search_policy_hash')
    require(isinstance(policy, str) and len(policy) == 64
            and all(char in '0123456789abcdef' for char in policy),
            'historical-router-replay-policy')
    estimates = result.get('estimates')
    archived_pools = {pool['pool_id']: pool for pool in selected.get('pools', [])}
    live_fields = {'snapshotRef', 'quoteViewId', 'graphVersion', 'protocolViewIds', 'quoteId'}
    require(isinstance(estimates, list) and len(estimates) == len(request_rows)
            and all(isinstance(estimate, dict) and estimate.get('estimateOnly') is True
                    and not live_fields.intersection(estimate) and estimate.get('kind') == request.get('kind')
                    and estimate.get('chainKey') == request.get('chainKey')
                    for estimate, request in zip(estimates, request_rows)),
            'historical-router-replay-estimates')
    if 'economic_policy_hash' in result:
        economic_policy = result['economic_policy_hash']
        require(isinstance(economic_policy, str) and len(economic_policy) == 64
                and all(char in '0123456789abcdef' for char in economic_policy)
                and all(estimate.get('economicPolicyHash') == economic_policy for estimate in estimates),
                'historical-router-replay-economic-policy-binding')
    if 'quote_timeout_ms' in result:
        timeout_ms = result['quote_timeout_ms']
        require(type(timeout_ms) is int and timeout_ms > 0
                and all(isinstance(estimate.get('quality'), dict)
                        and estimate['quality'].get('quoteTimeoutMs') == timeout_ms
                        for estimate in estimates),
                'historical-router-replay-timeout-binding')
    for estimate, request in zip(estimates, request_rows):
        if 'estimate_request_binding_version' in result:
            require(result['estimate_request_binding_version'] == 1
                    and estimate.get('requestSha256') == canonical_json_digest(request)
                    and estimate.get('searchPolicyHash', policy) == policy
                    and all(estimate.get(token) == request.get(token) for token in ('sellToken', 'buyToken')),
                    'historical-router-replay-request-row-binding')
        require((estimate.get('quality') or {}).get('historicalSettlement') == route_authority,
                'historical-router-replay-settlement-binding')
        if 'quote_timeout_ms' in result:
            require('routes' in estimate, 'historical-router-replay-route-path')
        if estimate['kind'] == 'EXACT_IN' and 'sellAmount' in request:
            require(estimate.get('sellAmount') == request['sellAmount']
                    and estimate.get('consumedIn') == request['sellAmount']
                    and estimate.get('refund') == '0',
                    'historical-router-replay-exact-in-amount-binding')
        if estimate['kind'] == 'EXACT_OUT' and 'buyAmount' in request:
            require(estimate.get('buyAmount') == request['buyAmount']
                    and estimate.get('minBuyAmount') == request['buyAmount'],
                    'historical-router-replay-exact-out-amount-binding')
            amounts = (estimate.get('grossBuyAmount'), estimate.get('outputSurplus'),
                       request['buyAmount'])
            gross, surplus, target = (
                archived_quote_amount(amount, 'historical-router-replay-output-surplus') for amount in amounts)
            require(target > 0 and gross == target + surplus,
                    'historical-router-replay-output-surplus')
        if estimate['kind'] == 'EXACT_OUT' and 'maxSellAmount' in request:
            amounts = (estimate.get('requiredSellAmount'), estimate.get('unusedInputBudget'),
                       request['maxSellAmount'])
            required, unused, maximum = (
                archived_quote_amount(amount, 'historical-router-replay-input-budget') for amount in amounts)
            require(required > 0 and required + unused == maximum,
                    'historical-router-replay-input-budget')
        if 'routes' in estimate:
            routes = estimate['routes']
            exact_in = estimate['kind'] == 'EXACT_IN'
            input_field = 'consumedIn' if exact_in else 'requiredSellAmount'
            label = 'historical-router-replay-route-amounts'
            require(isinstance(routes, list) and routes
                    and all(isinstance(route, dict) for route in routes), label)
            quality = estimate.get('quality')
            search = quality.get('candidateSearch') if isinstance(quality, dict) else None
            allocation = quality.get('retainedAllocationScope') if isinstance(quality, dict) else None
            if isinstance(allocation, dict):
                max_splits = allocation.get('maxSplits')
                path_count = allocation.get('pathCount')
                deferred_count = allocation.get('deferredPathCount', 0)
                ordinary_count = path_count - deferred_count if (
                    type(path_count) is int and type(deferred_count) is int) else None
                require(type(max_splits) is int and type(path_count) is int
                        and type(deferred_count) is int and 0 <= deferred_count < path_count
                        and len(routes) <= max_splits <= path_count,
                        'historical-router-replay-split-limit')
                if isinstance(search, dict):
                    max_candidates = search.get('maxCandidates')
                    retained_paths = search.get('retainedPaths')
                    require(type(max_candidates) is int and type(retained_paths) is int
                            and retained_paths == ordinary_count <= max_candidates,
                            'historical-router-replay-candidate-count')
            constraints = request.get('constraints')
            requested_hops = constraints.get('maxHops') if isinstance(constraints, dict) else None
            max_hops = search.get('maxHops') if isinstance(search, dict) else requested_hops
            require(max_hops is None or (type(max_hops) is int and 1 <= max_hops <= 4),
                    'historical-router-replay-hop-limit')
            require(requested_hops is None or max_hops == requested_hops,
                    'historical-router-replay-hop-limit')
            for route in routes:
                path = route.get('path') if exact_in else route
                require(isinstance(path, dict), 'historical-router-replay-route-path')
                tokens, edges = path.get('tokens'), path.get('edges')
                require(isinstance(tokens, list) and isinstance(edges, list) and edges
                        and len(tokens) == len(edges) + 1
                        and all(isinstance(token, str) for token in tokens)
                        and len(set(tokens)) == len(tokens)
                        and (max_hops is None or len(edges) <= max_hops)
                        and tokens[0] == request.get('sellToken')
                        and tokens[-1] == request.get('buyToken')
                        and all(isinstance(edge, dict) and edge.get('to') == token
                                for edge, token in zip(edges, tokens[1:])),
                        'historical-router-replay-route-path')
                if not exact_in:
                    amounts = path.get('amounts')
                    require(isinstance(amounts, list) and len(amounts) == len(tokens)
                            and amounts[0] == path.get('amount_in')
                            and amounts[-1] == path.get('amount_out')
                            and all(archived_quote_amount(amount, label) > 0 for amount in amounts),
                            'historical-router-replay-hop-amounts')
                    surplus = path.get('intermediate_surplus', {})
                    require(isinstance(surplus, dict)
                            and surplus.keys() <= set(tokens[1:-1])
                            and all(archived_quote_amount(amount, label) > 0
                                    for amount in surplus.values()),
                            'historical-router-replay-intermediate-surplus')
                used_pools = set()
                previous_paired = False
                for index, edge in enumerate(edges):
                    paired = edge.get('orca_two_hop', False)
                    require(type(paired) is bool
                            and (not paired or (not previous_paired and index + 1 < len(edges))),
                            'historical-router-replay-orca-two-hop')
                    previous_paired = paired
                    if paired:
                        profiles = ('orca-whirlpools-static', 'orca-whirlpools-rewards',
                                    'orca-whirlpools-adaptive', 'orca-whirlpools-adaptive-dynamic',
                                    'orca-whirlpools-adaptive-rewards', 'orca-whirlpools-adaptive-token2022')
                        require(all(hop.get('protocol') in profiles and hop.get('from_token') is None
                                    for hop in edges[index:index + 2]),
                                'historical-router-replay-orca-two-hop')
                    pool_id = edge.get('pool_id')
                    pool = archived_pools.get(pool_id) if isinstance(pool_id, str) else None
                    require(pool is not None and edge.get('protocol') == pool['protocol'],
                            'historical-router-replay-route-pool')
                    require(pool_id not in used_pools, 'historical-router-replay-route-pool-cycle')
                    used_pools.add(pool_id)
                    direction = edge.get('zero_for_one')
                    require(type(direction) is bool, 'historical-router-replay-route-direction')
                    multi_asset = pool.get('multi_asset')
                    if multi_asset is None:
                        token_in, token_out = ('token0', 'token1') if direction else ('token1', 'token0')
                        require(edge.get('from_token') is None and tokens[index] == pool[token_in]
                                and tokens[index + 1] == pool[token_out],
                                'historical-router-replay-route-direction')
                    else:
                        assets = {asset['token'] for asset in multi_asset['assets']}
                        require(direction is False and edge.get('from_token') == tokens[index]
                                and tokens[index] in assets and tokens[index + 1] in assets
                                and tokens[index] != tokens[index + 1],
                                'historical-router-replay-route-direction')
            for route_field, total_field in (('amount_in', input_field),
                                             ('amount_out', 'grossBuyAmount')):
                amounts = [route.get(route_field) for route in routes]
                total = estimate.get(total_field)
                require(sum(archived_quote_amount(amount, label) for amount in amounts)
                        == archived_quote_amount(total, label), label)
            if not exact_in:
                targets = [route.get('target_output', route['amount_out']) for route in routes]
                target = estimate.get('buyAmount')
                targets = [archived_quote_amount(amount, label) for amount in targets]
                require(sum(targets) == archived_quote_amount(target, label)
                        and all(0 < amount <= int(route['amount_out'])
                                for amount, route in zip(targets, routes)), label)
        quality = estimate.get('quality')
        if not isinstance(quality, dict):
            continue
        search = quality.get('candidateSearch')
        if isinstance(search, dict):
            pool_limit = search.get('maxPoolsPerHop')
            require(pool_limit is None or (type(pool_limit) is int and pool_limit > 0),
                    'historical-router-replay-pool-limit')
            require(search.get('poolLimitHit') is not True or pool_limit is not None,
                    'historical-router-replay-pool-limit-binding')
            for flag in ('poolLimitHit', 'traversalLimitHit'):
                if flag in search:
                    require(type(search[flag]) is bool
                            and (not search[flag] or (search.get('budgetExhausted') is True
                                                     and quality.get('budgetExhausted') is True)),
                            'historical-router-replay-candidate-budget')
        traversal = quality.get('traversalBudget')
        if traversal is not None:
            require(isinstance(traversal, dict)
                    and type(traversal.get('maxTouchedTicks')) is int
                    and traversal['maxTouchedTicks'] > 0
                    and type(traversal.get('consumedSteps')) is int
                    and 0 <= traversal['consumedSteps'] <= traversal['maxTouchedTicks']
                    and type(traversal.get('budgetExhausted')) is bool
                    and (not traversal['budgetExhausted']
                         or (traversal['consumedSteps'] == traversal['maxTouchedTicks']
                             and quality.get('budgetExhausted') is True)),
                    'historical-router-replay-traversal-budget')
        if isinstance(search, dict) and search.get('traversalLimitHit') is True:
            require(traversal is not None,
                    'historical-router-replay-traversal-limit-binding')
    return result


def archived_account_map(selected):
    def raw_key(value, width):
        require(isinstance(value, str) and 0 < len(value) <= (width * 138) // 100 + 1,
                'historical-native-account-key')
        raw = b58decode(value)
        require(len(raw) == width, 'historical-native-account-key')
        return raw

    def u64_bytes(value):
        require(type(value) is int and 0 <= value < 2**64, 'historical-native-account-number')
        return value.to_bytes(8, 'big')

    mapping = {}
    for address, row in selected['accounts'].items():
        account = row['account']
        write = row['write_bank']
        require(type(write['slot']) is int and write['slot'] <= selected['bank']['slot']
                and (write['slot'] < selected['bank']['slot'] or write == selected['bank']),
                'historical-native-account-bank')
        require(type(account['executable']) is bool and type(row['is_startup']) is bool,
                'historical-native-account-flags')
        data = account_bytes(account)
        signature = row['transaction_signature']
        fields = (b'xone/solana/account-v1\0', u64_bytes(write['slot']), u64_bytes(write['bank_id']),
                  raw_key(address, 32), raw_key(account['owner'], 32), u64_bytes(account['lamports']),
                  bytes((account['executable'], row['is_startup'])), u64_bytes(account['rentEpoch']),
                  u64_bytes(row['write_version']), u64_bytes(len(data)), data,
                  b'\0' if signature is None else b'\1' + raw_key(signature, 64))
        fingerprint = hashlib.sha256()
        for field in fields:
            fingerprint.update(field)
        require(fingerprint.hexdigest() == row['account_sha256'], 'historical-native-account-fingerprint')
        mapping[address] = account
    return mapping


def archived_pool_state(pool, clock):
    profiles = (('raydium-cpmm', 'raydium_cpmm'), ('raydium-clmm', 'raydium_clmm'),
                ('orca-whirlpools', 'orca_whirlpool'))
    states = [(protocol, pool[key]) for protocol, key in profiles if pool.get(key) is not None]
    require(len(states) == 1 and pool['token_behavior'] == 'standard', 'historical-native-pool-profile')
    protocol, state = states[0]
    require(state['bank_slot'] == clock['slot'] and state['bank_epoch'] == clock['epoch']
            and state['bank_unix_timestamp'] == clock['unix_timestamp'],
            'historical-native-pool-clock')
    return protocol, state


def archived_program_image(address, state, mapping, slot):
    pd = state['programdata']
    require(pd == programdata_pda(address) and pd in mapping and mapping.get(address, {}).get('owner') == LOADER,
            'historical-native-programdata-address')
    payload = program_payload(address, mapping, slot)
    require(digest(payload) == state['program_code_sha256']
            and struct.unpack_from('<Q', account_bytes(mapping[pd]), 4)[0] == state['deployed_slot'],
            'historical-native-program-binding')
    return payload


def archived_clmm_token_image(mapping, slot):
    payload = program_payload(TOKEN22, mapping, slot)
    programdata = mapping.get(programdata_pda(TOKEN22))
    deployment = struct.unpack_from('<Q', account_bytes(programdata), 4)[0] if programdata else None
    expected_code = CLMM_TOKEN22_UPGRADE_CODE if deployment == CLMM_TOKEN22_UPGRADE_SLOT else CLMM_TOKEN22_LEGACY_CODE
    require(digest(payload) == expected_code, 'historical-native-clmm-program-binding')
    return payload


def archived_pool_execution(pool, mapping, clock, a_to_b, bank_evidence_sha256):
    protocol, state = archived_pool_state(pool, clock)
    require(not state.get('token_2022'), 'historical-native-classic-token-required')
    address = state['program_id']
    pd = state['programdata']
    payload = archived_program_image(address, state, mapping, clock['slot'])
    require(digest(program_payload(TOKEN, mapping, clock['slot'])) == state['token_program_code_sha256'],
            'historical-native-program-binding')
    require(mapping.get(pool['pool_id'], {}).get('owner') == address, 'historical-native-pool-owner')
    parsed = parse_pool(protocol, pool['pool_id'], mapping[pool['pool_id']])
    require((parsed['mint_a'], parsed['mint_b'], parsed['vault_a'], parsed['vault_b'])
            == (pool['token0'], pool['token1'], state['vault0'], state['vault1']), 'historical-native-pool-binding')
    for token in (pool['token0'], pool['token1']):
        require(mapping.get(token, {}).get('owner') == TOKEN, 'historical-native-classic-token-required')
    extras = pool_extra_keys(parsed, address)
    if protocol == 'raydium-clmm':
        archived_clmm_token_image(mapping, clock['slot'])
        require(digest(program_payload(MEMO, mapping, clock['slot'])) == MEMO_CODE, 'historical-native-memo-program-binding')
        width = parsed['tick_spacing'] * 60
        center = (parsed['tick_current'] // width) * width
        arrays = [row for row in state['tick_arrays']
                  if (row['start_tick_index'] <= center if a_to_b else row['start_tick_index'] >= center)
                  and any(tick['liquidity_gross'] != '0'
                          or any(tick.get('limit_orders', {}).get(field, 0) > 0
                                 for field in ('orders_amount', 'part_filled_orders_remaining'))
                          for tick in row['ticks'])]
        arrays.sort(key=lambda row: row['start_tick_index'], reverse=a_to_b)
        extras['swap_tick_arrays'] = [row['address'] for row in arrays]
        require(extras['swap_tick_arrays'], 'historical-native-clmm-tick-window')
        if not state.get('bitmap_extension'):
            extras.pop('bitmap')
    required = [parsed[key] for key in ('vault_a', 'vault_b', 'config')]
    if protocol != 'orca-whirlpools':
        required.append(parsed['observation'])
    if protocol == 'raydium-clmm':
        required.extend(extras['swap_tick_arrays'])
        if 'bitmap' in extras:
            required.append(extras['bitmap'])
    if protocol == 'orca-whirlpools':
        span = parsed['tick_spacing'] * 88
        offset = 0 if a_to_b else parsed['tick_spacing']
        start = ((parsed['tick_current'] + offset) // span) * span
        direction = -1 if a_to_b else 1
        ticks = {row['start']: row['address'] for row in extras['tick_arrays']}
        required.extend(ticks.get(start + index * span * direction) for index in range(3))
        required.append(extras['observation'])
    require(all(key in mapping for key in required), 'historical-native-execution-scope-incomplete')
    binding = {'program': address, 'programdata': pd, 'upgrade_slot': state['deployed_slot'],
               'observed_context_slot': clock['slot'], 'payload_sha256': digest(payload),
               'bank_evidence_sha256': bank_evidence_sha256}
    manifest = {'catalog_row': {'id': f'{protocol}:{pool["pool_id"]}', 'protocol': protocol,
                                'address': address, 'upgrade': {'programdata': pd}},
                'pool': parsed, 'extras': extras, 'binding': binding}
    return manifest, binding


def archived_execution_state(verified):
    selected = verified['owner_replay']['bank_evidence']['selected']
    mapping = archived_account_map(selected)
    require(CLOCK in mapping, 'historical-native-clock-missing')
    clock = decode_clock(account_bytes(mapping[CLOCK]))
    require(clock['slot'] == selected['bank']['slot'], 'historical-native-clock-slot')
    pools = {pool['pool_id']: pool for pool in selected['pools']}
    return mapping, clock, pools


def replay_archived_native_quotes(verified):
    quotes = verified['router_offline_quotes']
    evidence_sha = verified['verification']['bank_evidence_sha256']
    mapping, clock, pools = archived_execution_state(verified)
    results = []
    for estimate in quotes['estimates']:
        kind = estimate['kind']
        require(kind in ('EXACT_IN', 'EXACT_OUT') and len(estimate['routes']) == 1,
                'historical-native-single-swap-required')
        route = estimate['routes'][0]
        path = route['path'] if kind == 'EXACT_IN' else route
        require(len(path['edges']) == 1 and len(path['tokens']) == 2, 'historical-native-single-swap-required')
        edge = path['edges'][0]
        pool = pools.get(edge['pool_id'])
        a_to_b = edge['zero_for_one']
        require(pool is not None and type(a_to_b) is bool and edge['protocol'] == pool['protocol'],
                'historical-native-quote-pool')
        expected_tokens = [pool['token0'], pool['token1']]
        if not a_to_b:
            expected_tokens.reverse()
        require(path['tokens'] == expected_tokens and edge['to'] == expected_tokens[1],
                'historical-native-quote-direction')
        if kind == 'EXACT_IN':
            amount = int(estimate['consumedIn'])
            target = None
            require(estimate['consumedIn'] == estimate['sellAmount'] == route['amount_in'] == path['amount_in']
                    and estimate['refund'] == '0', 'historical-native-exact-in-consumption')
        else:
            amount = int(estimate['requiredSellAmount'])
            target = int(estimate['buyAmount'])
            require(estimate['requiredSellAmount'] == route['amount_in']
                    and estimate['minBuyAmount'] == estimate['buyAmount']
                    and path.get('target_output', path['amount_out']) == estimate['buyAmount'],
                    'historical-native-exact-out-consumption')
        gross = int(estimate['grossBuyAmount'])
        require(gross == int(path['amount_out']), 'historical-native-quote-output')
        manifest, binding = archived_pool_execution(pool, mapping, clock, a_to_b, evidence_sha)
        execution = run_native_accounts(manifest, mapping, binding, clock, amount=amount,
                                        minimum_amount_out=gross, a_to_b=a_to_b, exact_out=target, archived=True)
        swap = execution['cases'][1]
        require(execution['controlled_net_recipient_verified'] and swap['net_recipient_raw_delta'] == gross
                and (target is None or swap['required_input_raw'] == amount), 'historical-native-quote-amount-mismatch')
        results.append({'estimate_sha256': canonical_json_digest(estimate), 'pool_id': pool['pool_id'],
                        'kind': kind, 'input': str(amount), 'recipient_token_delta': str(gross), 'execution': execution})
    return {'scope': 'OWNER_ARCHIVED_ACCOUNT_SBF_SINGLE_SWAP_COMPARISON', 'evidence_only': True,
            'archive_checksum': quotes['archive_checksum'], 'bank_evidence_sha256': evidence_sha,
            'request_sha256': quotes['request_sha256'], 'search_policy_hash': quotes['search_policy_hash'],
            'cases': results}


def route_authority():
    _, Pubkey, Keypair, *_ = native_imports()
    payer = Keypair.from_seed(hashlib.sha256(b'XONE-archived-route-local-payer').digest())
    recipient = Pubkey.from_bytes(hashlib.sha256(b'XONE-archived-route-local-recipient').digest())
    return payer, str(recipient)


def route_programs(recipe, pools, mapping, clock):
    slot = clock['slot']
    token = program_payload(TOKEN, mapping, slot)
    programs = {TOKEN: token}
    swap_programs = set()
    for pool_id in recipe['poolIds']:
        require(pool_id in pools, 'historical-native-route-pool')
        protocol, state = archived_pool_state(pools[pool_id], clock)
        program = state['program_id']
        programs[program] = archived_program_image(program, state, mapping, slot)
        swap_programs.add(program)
        require(digest(token) == state['token_program_code_sha256'], 'historical-native-program-binding')
        if protocol == 'raydium-clmm':
            programs[TOKEN22] = archived_clmm_token_image(mapping, slot)
        if state.get('token_2022'):
            programs[TOKEN22] = archived_program_image(TOKEN22, state['token_2022'], mapping, slot)
    instruction_programs = {instruction['programId'] for instruction in recipe['instructions']}
    require(swap_programs and instruction_programs - {COMPUTE_BUDGET} == swap_programs,
            'historical-native-route-program')
    if any(meta['pubkey'] == MEMO for instruction in recipe['instructions'] for meta in instruction['accounts']):
        memo = program_payload(MEMO, mapping, slot)
        require(digest(memo) == MEMO_CODE, 'historical-native-memo-program-binding')
        programs[MEMO] = memo
    return programs


def route_token_balance(account):
    require(account is not None and not account.executable, 'historical-native-route-token-account')
    program, data = str(account.owner), bytes(account.data)
    require(len(data) >= 165 and data[108] == 1, 'historical-native-route-token-layout')
    withheld = 0
    if program == TOKEN:
        require(len(data) == 165, 'historical-native-route-token-layout')
    else:
        require(program == TOKEN22 and len(data) in (178, 182) and data[165] == 2,
                'historical-native-route-token-layout')
        cursor, extensions = 166, set()
        while cursor < len(data):
            kind, size = struct.unpack_from('<HH', data, cursor)
            cursor += 4
            require((kind, size) in ((2, 8), (7, 0)) and kind not in extensions and cursor + size <= len(data),
                    'historical-native-route-token-layout')
            extensions.add(kind)
            if kind == 2:
                withheld = struct.unpack_from('<Q', data, cursor)[0]
            cursor += size
        require(2 in extensions, 'historical-native-route-token-layout')
    identity = (program, b58encode(data[:32]), b58encode(data[32:64]))
    return identity, struct.unpack_from('<Q', data, 64)[0], withheld


def run_archived_route(recipe, block, mapping, clock, pools, payer, recipient):
    LiteSVM, Pubkey, _, _, _, Transaction, Account, Clock = native_imports()
    from solders.compute_budget import ComputeBudget

    programs = route_programs(recipe, pools, mapping, clock)
    compute_budget = ComputeBudget(True)
    compute_budget.compute_unit_limit = 1_400_000
    svm = (LiteSVM().with_mainnet_features().with_compute_budget(compute_budget)
           .with_blockhash_check(False).with_sigverify(True))
    for program, payload in programs.items():
        svm.add_program_with_loader(Pubkey.from_string(program), payload, Pubkey.from_string(mapping[program]['owner']))
    for key, account in mapping.items():
        svm.set_account(Pubkey.from_string(key), Account(account['lamports'], account_bytes(account),
                        Pubkey.from_string(account['owner']), account['executable'], account['rentEpoch']))
    svm.set_clock(Clock(**clock))
    payer_key = str(payer.pubkey())
    wallet_specs = recipe['walletAccounts']
    vault_deltas = recipe['vaultDeltas']
    require(not ({payer_key, recipient} | set(wallet_specs)).intersection(mapping)
            and {recipe['sourceTokenAccount'], recipe['destinationTokenAccount']} <= wallet_specs.keys()
            and vault_deltas.keys() <= mapping.keys(), 'historical-native-route-account-binding')
    svm.airdrop(payer.pubkey(), 10_000_000_000)
    for key, spec in wallet_specs.items():
        program, mint, owner, initial = spec['tokenProgram'], spec['mint'], spec['owner'], int(spec['initial'])
        require(owner in (payer_key, recipient) and mapping.get(mint, {}).get('owner') == program
                and program in (TOKEN, TOKEN22) and program in programs, 'historical-native-route-wallet-binding')
        data = bytearray(165)
        data[:32] = b58decode(mint)
        data[32:64] = b58decode(owner)
        struct.pack_into('<Q', data, 64, initial)
        data[108] = 1
        if program == TOKEN22:
            data.extend(struct.pack('<BHHQHH', 2, 2, 8, 0, 7, 0))
        rent = svm.minimum_balance_for_rent_exemption(len(data))
        lamports = rent
        if mint == WSOL:
            require(program == TOKEN, 'historical-native-route-wsol-program')
            struct.pack_into('<IQ', data, 109, 1, rent)
            lamports += initial
        require(lamports < 2**64, 'historical-native-route-wallet-lamports')
        svm.set_account(Pubkey.from_string(key), Account(lamports, bytes(data), Pubkey.from_string(program), False, 0))

    tracked = sorted(set(wallet_specs) | set(vault_deltas))
    before = {key: route_token_balance(svm.get_account(Pubkey.from_string(key))) for key in tracked}
    wire = base64.b64decode(recipe['unsignedTransaction'], validate=True)
    require(len(wire) <= 1232 and wire[:65] == b'\x01' + bytes(64), 'historical-native-route-wire')
    transaction = Transaction.from_bytes(wire)
    message = transaction.message
    keys = [str(key) for key in message.account_keys]
    require(keys[0] == payer_key and message.header.num_required_signatures == 1
            and str(message.recent_blockhash) == block['hash']
            and len(message.instructions) == len(recipe['instructions']), 'historical-native-route-message')
    for actual, expected in zip(message.instructions, recipe['instructions']):
        require(keys[actual.program_id_index] == expected['programId']
                and [keys[index] for index in actual.accounts] == [meta['pubkey'] for meta in expected['accounts']]
                and bytes(actual.data) == base64.b64decode(expected['dataBase64'], validate=True),
                'historical-native-route-instruction')
    transaction.sign([payer], message.recent_blockhash)
    native = json.loads(svm.send_transaction(transaction).to_json())
    require('err' not in native, f'historical-native-route-failed:{native.get("err")}')
    after = {key: route_token_balance(svm.get_account(Pubkey.from_string(key))) for key in tracked}
    for key, spec in wallet_specs.items():
        identity, quantity, withheld = after[key]
        require(identity == before[key][0] == (spec['tokenProgram'], spec['mint'], spec['owner'])
                and before[key][1:] == (int(spec['initial']), 0) and quantity == int(spec['finalAmount'])
                and withheld == int(recipe['walletWithheld'].get(key, '0')), 'historical-native-route-wallet-amount')
    for key, expected in vault_deltas.items():
        identity, amount, withheld = after[key]
        require(identity == before[key][0] and amount - before[key][1] == int(expected['balance'])
                and withheld - before[key][2] == int(expected['withheld']), 'historical-native-route-vault-amount')
    source, destination = recipe['sourceTokenAccount'], recipe['destinationTokenAccount']
    sell_amount, buy_amount = before[source][1] - after[source][1], after[destination][1] - before[destination][1]
    require(sell_amount == int(recipe['inputAmount']) and buy_amount == int(recipe['outputAmount']),
            'historical-native-route-amount')
    return {'synthetic_local_funding': True, 'historical_original_bank_verified': False,
            'input': str(sell_amount), 'recipient_token_delta': str(buy_amount),
            'wallet_accounts': {key: {'before': str(before[key][1]), 'after': str(after[key][1]),
                                      'withheld': str(after[key][2])} for key in wallet_specs},
            'vault_deltas': {key: {'balance': str(after[key][1] - before[key][1]),
                                   'withheld': str(after[key][2] - before[key][2])} for key in vault_deltas},
            'transaction_sha256': digest(bytes(transaction)),
            'runtime_feature_policy': 'pinned LiteSVM mainnet feature set', 'native_result': native,
            'loaded_programs': {key: digest(payload) for key, payload in programs.items()}}


def replay_archived_routes(verified, payer, recipient):
    quotes = verified['router_offline_quotes']
    rows = quotes.get('offline_route_replays')
    estimates = quotes['estimates']
    require(isinstance(rows, list) and len(rows) == len(estimates), 'historical-native-route-count')
    mapping, clock, pools = archived_execution_state(verified)
    cases = []
    for estimate, row in zip(estimates, rows):
        expected_input = estimate['consumedIn'] if estimate['kind'] == 'EXACT_IN' else estimate['requiredSellAmount']
        recipe = row['recipe']
        require(row['estimate_sha256'] == canonical_json_digest(estimate) and recipe['evidenceOnly'] is True
                and estimate['quality'].get('historicalSettlement') == {
                    'payer': str(payer.pubkey()), 'recipient': recipient}
                and recipe['inputAmount'] == expected_input and recipe['outputAmount'] == estimate['grossBuyAmount'],
                'historical-native-route-estimate-binding')
        result = run_archived_route(recipe, quotes['block'], mapping, clock, pools, payer, recipient)
        cases.append({'estimate_sha256': row['estimate_sha256'], 'recipe_sha256': canonical_json_digest(recipe),
                      'kind': estimate['kind'], 'execution': result})
    return {'scope': 'OWNER_ARCHIVED_ACCOUNT_SBF_ATOMIC_ROUTE_COMPARISON', 'evidence_only': True,
            'archive_checksum': quotes['archive_checksum'], 'bank_evidence_sha256': quotes['bank_evidence_sha256'],
            'request_sha256': quotes['request_sha256'], 'search_policy_hash': quotes['search_policy_hash'],
            'cases': cases}


def attach_quote_replays(result, binary, config, requests, *, native_route=False, native_single_pool=False):
    if native_route:
        payer, recipient = route_authority()
        result['router_offline_quotes'] = replay_archived_quotes(
            binary, config, requests, result, route_authority={'payer': str(payer.pubkey()), 'recipient': recipient})
        result['native_route'] = replay_archived_routes(result, payer, recipient)
    else:
        result['router_offline_quotes'] = replay_archived_quotes(binary, config, requests, result)
        if native_single_pool:
            result['native_single_pool'] = replay_archived_native_quotes(result)


OWNER_TRANSPORT_SCOPE = 'SOLANA_PARSER_KAFKA_CAPTURE_TRANSPORT'
OWNER_TRANSPORT_MAX_BYTES = 64 << 10
OWNER_TRANSPORT_FIELDS = {'version', 'scope', 'chain_key', 'owner_assignment_version', 'approved_topic',
                          'journal', 'control', 'api_tls', 'client_tls'}
OWNER_CONTROL_FIELDS = {'backend', 'dsn_file', 'instance_id', 'lease_ttl_ms', 'renewal_ms',
                        'min_commit_remaining_ms', 'allow_plaintext_development'}
OWNER_KAFKA_FIELDS = {'brokers', 'topics', 'replica_id', 'chunk_bytes', 'transaction_timeout_ms', 'max_tail_records',
                      'security_protocol', 'allow_plaintext_development', 'tls_ca_file', 'tls_cert_file', 'tls_key_file'}
OWNER_TLS_FIELDS = {'ca_file', 'cert_file', 'key_file'}


def read_owner_transport(raw, chain=None):
    try:
        document = json.loads(raw, object_pairs_hook=unique_object)
    except (UnicodeError, ValueError) as error:
        raise VerificationError('native-capture-owner-transport-json') from error
    require(isinstance(document, dict) and set(document) == OWNER_TRANSPORT_FIELDS and type(document['version']) is int
            and document['version'] == 1 and document['scope'] == OWNER_TRANSPORT_SCOPE
            and isinstance(document['chain_key'], str) and document['chain_key'].startswith('solana:')
            and (chain is None or document['chain_key'] == chain) and type(document['owner_assignment_version']) is int
            and 0 < document['owner_assignment_version'] < 1 << 63, 'native-capture-owner-transport')
    topic = document['approved_topic']
    require(isinstance(topic, str) and re.fullmatch(r'[A-Za-z0-9._-]{1,249}', topic)
            and topic not in ('.', '..'), 'native-capture-owner-topic')
    journal, control = document['journal'], document['control']
    require(isinstance(journal, dict) and set(journal) == {'transport', 'kafka'} and journal['transport'] == 'kafka'
            and isinstance(control, dict) and set(control) == OWNER_CONTROL_FIELDS and control['backend'] == 'postgres'
            and control['allow_plaintext_development'] is False, 'native-capture-owner-transport')
    kafka = journal['kafka']
    require(isinstance(kafka, dict) and set(kafka) == OWNER_KAFKA_FIELDS and kafka['topics'] == {document['chain_key']: topic}
            and kafka['security_protocol'] == 'SSL' and kafka['allow_plaintext_development'] is False,
            'native-capture-owner-kafka')
    require(all(isinstance(document[key], dict) and set(document[key]) == OWNER_TLS_FIELDS
                for key in ('api_tls', 'client_tls')), 'native-capture-owner-tls')
    return document


def resolved_owner_transport(document, root):
    # Resolve relative references lexically so replay can check the binding
    # with the original public directory name and without opening credentials.
    def file_path(value):
        require(isinstance(value, str) and value == value.strip() and value and '\0' not in value
                and len(value) <= 4096, 'native-capture-owner-secret-path')
        return os.path.abspath(root / value)

    transport = copy.deepcopy(document)
    for key in ('api_tls', 'client_tls'):
        transport[key] = {name: file_path(value) for name, value in transport[key].items()}
    transport['control']['dsn_file'] = file_path(transport['control']['dsn_file'])
    for name in ('tls_ca_file', 'tls_cert_file', 'tls_key_file'):
        kafka = transport['journal']['kafka']
        kafka[name] = file_path(kafka[name])
    return transport


def capture_owner_config(source_file, directory, port=0, *, publication_witness=None, owner_transport=None):
    from configuration import config_for, save_config

    source_file = source_file.resolve(strict=True)
    source = read_bounded_json(source_file, 64 << 10, 'native-capture-source')
    require(isinstance(source, dict) and all(isinstance(source.get(field), str) and source[field]
            for field in ('catalog_file', 'manifest_directory', 'endpoint', 'source_id')), 'native-capture-source-shape')
    for field in ('catalog_file', 'manifest_directory', 'token_file'):
        if source.get(field) is not None:
            source[field] = str((source_file.parent / source[field]).resolve(strict=True))
    require(Path(source['manifest_directory']).is_dir(), 'native-capture-manifest-directory')
    catalog = read_bounded_json(source['catalog_file'], 32 << 20, 'native-capture-catalog')
    require(isinstance(catalog, dict) and catalog.get('version') == 1
            and isinstance(catalog.get('chain_key'), str)
            and isinstance(catalog.get('genesis_hash'), str)
            and isinstance(catalog.get('pools'), list) and catalog['pools'], 'native-capture-execution-catalog')
    if publication_witness is None:
        require(catalog.get('capture_execution_accounts') is True, 'native-capture-execution-catalog')
    else:
        require_parser_witness_independence(catalog['chain_key'], source, publication_witness)
        source['finalized_witness_rpc_urls'] = [publication_witness]
        source['require_native_receipt_details_witness'] = True
    chain = catalog['chain_key']
    require(chain.startswith('solana:') and chain[len('solana:'):]
            and all(char.isascii() and (char.isalnum() or char in '-_') for char in chain[len('solana:'):]),
            'native-capture-chain')
    for failover in source.get('failover_sources', []):
        for field in ('manifest_directory', 'token_file'):
            if failover.get(field):
                failover[field] = str((source_file.parent / failover[field]).resolve())
    pinned_catalog = directory / 'catalog.json'
    pinned_catalog.write_text(json.dumps(catalog, ensure_ascii=False, separators=(',', ':')), encoding='utf-8')
    source['catalog_file'] = str(pinned_catalog) if publication_witness is None else pinned_catalog.name
    config = config_for('chain-parser-rust', directory, secrets.token_urlsafe(32), port)
    config['history']['enabled'] = False
    config['startup']['max_baseline_age_ms'] = 120_000
    config['chains'] = [{'key': chain, 'owner_service': 'chain-parser-rust', 'assignment_version': 1,
                         'genesis_hash': catalog['genesis_hash'], 'rpc_urls': [], 'pools': catalog['pools'],
                         'confirmation_tag': 'finalized', 'auto_reorg_window': 128}]
    config['yellowstone'] = {chain: source}
    if owner_transport is not None:
        require(owner_transport['chain_key'] == chain, 'native-capture-owner-transport-chain')
        config['chains'][0]['assignment_version'] = owner_transport['owner_assignment_version']
        config['journal'].update(owner_transport['journal'])
        config['control'] = owner_transport['control']
        config['api']['tls'] = owner_transport['api_tls']
    archives = directory / 'state' / 'yellowstone' / (chain.replace(':', '-') + '.archives')
    return save_config(directory, config), archives, source, catalog


def sealed_archive_paths(root):
    if not root.is_dir():
        return []
    return [path for path in root.iterdir()
            if not path.is_symlink() and path.is_dir() and (path / 'OWNER_SEGMENT.json').is_file()]


@contextmanager
def capture_process(binary, config, log):
    with log.open('xb') as output:
        child = subprocess.Popen([str(binary.resolve()), '--config', str(config)],
                                 stdout=output, stderr=subprocess.STDOUT)
        try:
            yield child
        finally:
            if child.poll() is None:
                child.terminate()
                try:
                    child.wait(timeout=15)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait()
        require(child.returncode == 0, 'native-capture-service-shutdown')


@dataclass(frozen=True)
class CapturedBank:
    segment: Path
    receipt: dict
    slot: int
    blockhash: str
    report: dict


RETRY_RETAINED_BANK = object()
SCOPE_HANDOFF_ROUTE_UNAVAILABLE = object()
NATIVE_BANK_PAIR_ROUTE_UNAVAILABLE = object()
MAX_OWNER_REPORT_BYTES = 32 << 20
MAX_PUBLICATION_PAIR_BYTES = 2 * MAX_OWNER_REPORT_BYTES + (64 << 10)
# Captures retain two bounded owner reports and both the raw and parsed RPC responses.
MAX_PARSER_CAPTURE_EVIDENCE_BYTES = 512 << 20


def read_retained_bank(owner_url, token, chain, segment_id, checksum, slot, blockhash, timeout, **transport):
    parts = (chain, 'history-native-bank', segment_id, checksum, slot, blockhash)
    return read_retained_report(owner_url, token, parts, timeout, MAX_OWNER_REPORT_BYTES, **transport)


def read_retained_bank_pair(owner_url, token, chain, segment_id, checksum, pins, timeout, **transport):
    (first_slot, first_hash), (second_slot, second_hash) = pins
    parts = (chain, 'history-native-bank-pair', segment_id, checksum, first_slot, first_hash, second_slot, second_hash)
    return read_retained_report(owner_url, token, parts, timeout, 2 * MAX_OWNER_REPORT_BYTES + 3,
                                missing_route=True, **transport)


def read_retained_bank_pair_across_segments(owner_url, token, chain, first, second, timeout, **transport):
    parts = (chain, 'history-native-bank-pair', *first, *second)
    return read_retained_report(owner_url, token, parts, timeout, 2 * MAX_OWNER_REPORT_BYTES + 3, **transport)


def read_committed_scope_handoff(owner_url, token, chain, after, timeout, **transport):
    return read_retained_report(owner_url, token, (chain, 'scope-handoff'), timeout, MAX_OWNER_REPORT_BYTES,
                                query={'after': after}, missing_route=True,
                                missing_route_result=SCOPE_HANDOFF_ROUTE_UNAVAILABLE, **transport)


def read_committed_native_bank_pair(owner_url, token, chain, timeout, *, ending=None, **transport):
    return read_retained_report(owner_url, token, (chain, 'native-bank-pair'), timeout,
                                MAX_PUBLICATION_PAIR_BYTES, query=None if ending is None else {'ending': ending},
                                missing_route=True,
                                missing_route_result=NATIVE_BANK_PAIR_ROUTE_UNAVAILABLE, **transport)


def read_retained_report(owner_url, token, parts, timeout, limit, *, query=None, missing_route=False,
                         missing_route_result=None, tls_context=None, read_owner=None):
    suffix = '/'.join(urllib.parse.quote(str(value), safe='') for value in parts)
    if query is not None:
        suffix += '?' + urllib.parse.urlencode(query)
    path = f'/internal/chains/{suffix}'
    try:
        if read_owner is not None:
            status, raw = read_owner(path, timeout, limit)
            require(type(status) is int and 100 <= status <= 599 and isinstance(raw, bytes),
                    'native-capture-owner-response')
            require(len(raw) <= limit, 'native-capture-owner-report-size')
        else:
            from joint_quote_window import NoRedirect

            request = urllib.request.Request(
                owner_url + path, headers={'Authorization': 'Bearer ' + token, 'Accept': 'application/json'})
            handlers = [urllib.request.ProxyHandler({}), NoRedirect()]
            if tls_context is not None:
                require(owner_url.startswith('https://127.0.0.1:'), 'native-capture-owner-https')
                handlers.append(urllib.request.HTTPSHandler(context=tls_context))
            opener = urllib.request.build_opener(*handlers)
            with opener.open(request, timeout=timeout) as response:
                status, raw = response.status, response.read(limit + 1)
    except urllib.error.HTTPError as error:
        status, raw = error.code, error.read(4096)
    except (urllib.error.URLError, TimeoutError):
        return RETRY_RETAINED_BANK
    if status != 200:
        try:
            code = json.loads(raw[:4096]).get('error')
        except (ValueError, AttributeError, RecursionError):
            code = None
        if status == 404:
            if code in ('WAL_ARCHIVED_SEGMENT_NOT_FOUND', 'WAL_ARCHIVED_BANK_NOT_FOUND'):
                return None
            if missing_route and code is None:
                return missing_route_result
        if status == 503 and code == 'WAL_ARCHIVED_BANK_READ_BUSY':
            return RETRY_RETAINED_BANK
        raise VerificationError(f'native-capture-owner-read-http-{status}')
    require(len(raw) <= limit, 'native-capture-owner-report-size')
    try:
        return json.loads(raw, object_pairs_hook=unique_object if read_owner is not None else None)
    except (ValueError, RecursionError) as error:
        raise VerificationError('native-capture-owner-report-json') from error


def capture_receipts(archives, *, no_follow=False):
    receipts = []
    for segment in sealed_archive_paths(archives):
        manifest = segment / 'OWNER_SEGMENT.json'
        try:
            receipt = read_bounded_json(manifest, 4 << 20, 'native-capture-receipt',
                                        unique_keys=no_follow, no_follow=no_follow)
        except VerificationError:
            if not manifest.is_file():
                continue
            raise
        commit = receipt['commit']
        slot = commit['bank']['slot']
        require(receipt.get('version') == 1 and type(slot) is int and slot >= 0,
                'native-capture-receipt-shape')
        receipts.append((segment, receipt))
    return sorted(receipts, key=lambda row: row[1]['commit']['bank']['slot'], reverse=True)


def receipt_contains_bank(receipt, slot, blockhash):
    commit = receipt['commit']
    if (commit['bank']['slot'], commit['blockhash']) == (slot, blockhash):
        return True
    for reference in receipt.get('native_refs', []):
        fields = reference['filename'].removesuffix('.json').rsplit('-', 2)
        if len(fields) == 3 and fields[1] == str(slot) and reference['blockhash'] == blockhash:
            return True
    return False


def bank_matches_publication(evidence, selected, source):
    return (all(source[field] == selected[field]
                for field in ('source_id', 'session_id', 'wal_generation', 'manifest_sha256'))
            and source['bank_id'] == selected['bank']['bank_id']
            and source['wal_cursor'] == selected['cursor']['sequence']
            and source['wal_record_sha256'] == selected['cursor']['record_sha256']
            and source['catalog_identity'] == evidence['catalog_identity'])


def captured_owner_bank(segment, receipt, slot, blockhash, report, observation):
    commit = receipt['commit']
    evidence, selected, block = owner_bank_at_pin(report, receipt['checksum'], commit['chain'], slot, blockhash)
    require(report.get('commit_id') == commit['commit_id'], 'native-capture-owner-identity')
    if observation is not None:
        reference = observation['snapshot_ref']
        source = observation.get('owner_source')
        if (reference['block'] != block or reference['scope_hash'] != selected['scope_hash']
                or reference['adapter_set_hash'] != selected['adapter_set_hash']
                or (source is not None and not bank_matches_publication(evidence, selected, source))):
            return None
    return CapturedBank(segment, receipt, slot, blockhash, report)


def select_retained_bank(receipts, observations, read, missing):
    retry = False
    targets = (
        [(row['snapshot_ref']['block']['number_or_slot'], row['snapshot_ref']['block']['hash'], row)
         for row in reversed(observations)]
        if observations is not None else
        [(receipt['commit']['bank']['slot'], receipt['commit']['blockhash'], None) for _, receipt in receipts]
    )
    for slot, blockhash, observation in targets:
        for segment, receipt in receipts:
            if not receipt_contains_bank(receipt, slot, blockhash):
                continue
            commit = receipt['commit']
            checksum = receipt['checksum']
            pin = segment.name, checksum, slot, blockhash
            if pin in missing:
                continue
            report = read(commit['chain'], *pin)
            if report is RETRY_RETAINED_BANK:
                retry = True
                continue
            if report is None:
                missing.add(pin)
                continue
            captured = captured_owner_bank(segment, receipt, slot, blockhash, report, observation)
            if captured is None:
                missing.add(pin)
                continue
            return captured, False
    return None, retry


def select_retained_pair(receipts, pins, observations, read, unavailable):
    retry = False
    for segment, receipt in receipts:
        if not all(receipt_contains_bank(receipt, *pin) for pin in pins):
            continue
        key = segment.name, receipt['checksum'], pins
        if key in unavailable:
            continue
        reports = read(receipt['commit']['chain'], *key)
        if reports is RETRY_RETAINED_BANK:
            retry = True
            continue
        if reports is None:
            unavailable.add(key)
            continue
        require(isinstance(reports, list) and len(reports) == 2, 'native-capture-owner-pair-shape')
        pair = tuple(captured_owner_bank(segment, receipt, slot, blockhash, report, row)
                     for (slot, blockhash), report, row in zip(pins, reports, observations, strict=True))
        if all(pair):
            return pair, False
        unavailable.add(key)
    return None, retry


def select_cross_segment_pair(receipts, pins, observations, read, unavailable):
    eligible = [[(segment, receipt) for segment, receipt in receipts
                 if receipt_contains_bank(receipt, *pin)] for pin in pins]
    retry = False
    for first, first_receipt in eligible[0]:
        for second, second_receipt in eligible[1]:
            if first == second:
                continue
            key = ((first.name, first_receipt['checksum'], *pins[0]),
                   (second.name, second_receipt['checksum'], *pins[1]))
            if key in unavailable:
                continue
            chain = first_receipt['commit']['chain']
            require(chain == second_receipt['commit']['chain'], 'native-capture-bank-chain')
            reports = read(chain, *key)
            if reports is RETRY_RETAINED_BANK:
                retry = True
                continue
            if reports is None:
                unavailable.add(key)
                continue
            require(isinstance(reports, list) and len(reports) == 2, 'native-capture-owner-pair-shape')
            pair = tuple(captured_owner_bank(segment, receipt, slot, blockhash, report, row)
                         for segment, receipt, (slot, blockhash), report, row in zip(
                             (first, second), (first_receipt, second_receipt), pins, reports, observations,
                             strict=True))
            if all(pair):
                return pair, False
            unavailable.add(key)
    return None, retry


def consecutive_live_banks(parent, child, *, allow_generation_advance=False):
    first, second = parent['block'], child['block']
    scope_fields = ('canonical_epoch', 'schema_version', 'adapter_set_hash',
                    'scope_hash', 'writer_epoch', 'owner_service', 'owner_assignment_version')
    old_generation, new_generation = parent['online_generation'], child['online_generation']
    # The Parser can publish each complete Bank as a new generation of the
    # same scope. Router quote comparisons still call this with a fixed generation.
    if allow_generation_advance:
        generation_matches = (type(old_generation) is int and type(new_generation) is int
                              and 0 < old_generation <= new_generation < (1 << 64))
    else:
        generation_matches = old_generation == new_generation
    return (second['chain_key'] == first['chain_key']
            and second['number_or_slot'] > first['number_or_slot']
            and second['parent_hash'] == first['hash']
            and second['timestamp_ms'] >= first['timestamp_ms']
            and child['journal_seq'] == parent['journal_seq'] + 1
            and generation_matches
            and all(parent[field] == child[field] for field in scope_fields))


def published_scope_handoff(parent, child):
    old, new = (row['snapshot_ref'] for row in (parent, child))
    transition = child['owner_source'].get('scope_transition')
    scope_fields = ('canonical_epoch', 'schema_version', 'writer_epoch', 'owner_service', 'owner_assignment_version')
    return (isinstance(transition, dict) and transition.get('previous') == old
            and old['scope_hash'] != new['scope_hash'] and new['online_generation'] > old['online_generation']
            and new['journal_seq'] > old['journal_seq']
            and new['block']['chain_key'] == old['block']['chain_key']
            and new['block']['number_or_slot'] > old['block']['number_or_slot']
            and new['block']['timestamp_ms'] >= old['block']['timestamp_ms']
            and parent['owner_source']['session_id'] != child['owner_source']['session_id']
            and all(old[field] == new[field] for field in scope_fields))


def capture_sealed_archive(parser, config, archives, log, timeout, observe=None, observations=None, *,
                           scope_handoff=False, allow_generation_advance=False, tls_context=None):
    owner = read_bounded_json(config, 4 << 20, 'native-capture-owner-config')
    token = owner['api']['auth_token']
    owner_url = ('https://' if tls_context is not None else 'http://') + owner['api']['listen']
    transport = {} if tls_context is None else {'tls_context': tls_context}
    return _capture_sealed_archive(
        archives, timeout, owner_url, token, capture_process(parser, config, log), observe, observations,
        scope_handoff=scope_handoff, allow_generation_advance=allow_generation_advance, **transport)


def _capture_sealed_archive(archives, timeout, owner_url, token, process, observe, observations, *,
                            scope_handoff, allow_generation_advance, **transport):
    deadline = time.monotonic() + timeout
    no_follow = transport.get('read_owner') is not None
    missing = set()
    missing_pairs = set()

    def read_timeout():
        remaining = deadline - time.monotonic()
        require(remaining > 0, 'native-capture-seal-timeout')
        return min(remaining, 32)

    def read(chain, segment_id, checksum, slot, blockhash):
        return read_retained_bank(owner_url, token, chain, segment_id, checksum, slot, blockhash,
                                  read_timeout(), **transport)

    def read_pair(chain, segment_id, checksum, pins):
        return read_retained_bank_pair(owner_url, token, chain, segment_id, checksum, pins, read_timeout(), **transport)

    def read_pair_across(chain, first, second):
        return read_retained_bank_pair_across_segments(owner_url, token, chain, first, second,
                                                  read_timeout(), **transport)

    with process as child:
        while True:
            require(child is None or child.poll() is None, 'native-capture-parser-exited')
            require(time.monotonic() < deadline, 'native-capture-seal-timeout')
            if observe is not None:
                observe(deadline)
            if observations is None:
                receipts = capture_receipts(archives, no_follow=no_follow)
                bank, _ = select_retained_bank(receipts, None, read, missing)
                if bank is not None:
                    return bank
            elif len(observations) == 2:
                if scope_handoff:
                    require(published_scope_handoff(*observations), 'native-capture-scope-handoff')
                else:
                    require(consecutive_live_banks(*(row['snapshot_ref'] for row in observations),
                                                   allow_generation_advance=allow_generation_advance),
                            'native-capture-bank-continuity')
                receipts = capture_receipts(archives, no_follow=no_follow)
                latest_sealed = receipts[0][1]['commit']['bank']['slot'] if receipts else -1
                refs = [observation['snapshot_ref']['block'] for observation in observations]
                keys = tuple((ref['number_or_slot'], ref['hash']) for ref in refs)
                if scope_handoff:
                    if latest_sealed >= keys[-1][0]:
                        results = [select_retained_bank(receipts, [row], read, missing) for row in observations]
                        if all(bank is not None for bank, _ in results):
                            return tuple(bank for bank, _ in results)
                        require(any(pending for _, pending in results), 'native-capture-handoff-archived-banks')
                    time.sleep(min(0.2, max(0, deadline - time.monotonic())))
                    continue
                pair, pending = select_retained_pair(
                    receipts, keys, observations, read_pair, missing_pairs)
                if pair is None and not pending:
                    pair, pending = select_cross_segment_pair(receipts, keys, observations,
                                                              read_pair_across, missing_pairs)
                if pair is not None:
                    return pair
                if not pending and latest_sealed >= keys[-1][0]:
                    # A later capture can use the newest observation while its archive is retained.
                    retain_latest = any(receipt_contains_bank(receipt, *keys[-1]) for _, receipt in receipts)
                    observations[:] = observations[-1:] if retain_latest else []
            time.sleep(min(0.2, max(0, deadline - time.monotonic())))


def capture_with_live_router(parser, config, archives, router, directory, requests, timeout):
    from configuration import config_for, save_config
    from r01_public_catalog_solana_process import free_port, read_http

    owner = read_bounded_json(config, 4 << 20, 'native-capture-owner-config')
    chain = owner['chains'][0]
    token = owner['api']['auth_token']
    owner_url = 'http://' + owner['api']['listen']
    root = directory / 'live-router'
    router_config = config_for('dex-router', root, token, free_port())
    router_config['chains'] = [dict(chain, pools=[])]
    router_config['journal'].update(transport='http-development', source_urls=[owner_url],
                                    poll_interval_ms=200, max_payload_bytes=32 << 20)
    router_config['routing']['max_state_age_ms'] = owner['startup']['max_baseline_age_ms']
    router_url = 'http://' + router_config['api']['listen']
    observations = []
    last_observed_slot = -1

    live_config = save_config(root, router_config)
    with capture_process(router, live_config, root / 'router.log') as child:
        def observe(deadline):
            nonlocal last_observed_slot
            require(child.poll() is None, 'native-capture-router-exited')
            if len(observations) >= 2:
                return

            def read(url, request=None):
                remaining = deadline - time.monotonic()
                return read_http(url, token, request, timeout=min(remaining, 3)) if remaining > 0 else {}

            baseline = read(f'{owner_url}/internal/chains/{chain["key"]}/baseline')
            if baseline.get('http_status') != 200:
                return False
            reference = baseline['body']['reference']
            if reference['block']['number_or_slot'] <= last_observed_slot:
                return False
            quotes = []
            for request in requests:
                path = '/v1/quote' if request['kind'] == 'EXACT_IN' else '/v1/quote-exact-out'
                response = read(router_url + path, request)
                quote = response.get('body') or {}
                if response.get('http_status') != 200 or quote.get('snapshotRef') != reference:
                    return False
                require(quote.get('estimateOnly') is True and quote.get('kind') == request['kind'],
                        'native-capture-router-quote-binding')
                if request['kind'] == 'EXACT_IN':
                    require(quote.get('consumedIn') == request['sellAmount'] and quote.get('refund') == '0',
                            'native-capture-router-input-binding')
                else:
                    require(quote.get('buyAmount') == request['buyAmount']
                            and archived_quote_amount(quote.get('requiredSellAmount'), 'native-capture-router-input')
                            <= archived_quote_amount(request['maxSellAmount'], 'native-capture-router-input-cap'),
                            'native-capture-router-output-binding')
                quotes.append(quote)
            if observations and not consecutive_live_banks(observations[-1]['snapshot_ref'], reference):
                observations.clear()
            observations.append({'snapshot_ref': reference, 'quotes': quotes})
            last_observed_slot = reference['block']['number_or_slot']

        sealed = capture_sealed_archive(
            parser, config, archives, directory / 'parser.log', timeout, observe, observations)
    return sealed, observations


def parser_scope_pool_ids(pool_ids):
    require(isinstance(pool_ids, list) and 0 < len(pool_ids) <= 100_000
            and all(isinstance(pool, str) and 32 <= len(pool) <= 44 and len(b58decode(pool)) == 32
                    for pool in pool_ids) and len(set(pool_ids)) == len(pool_ids), 'native-capture-scope-pool-ids')
    return sorted(pool_ids)


def read_expected_scope_handoff(path):
    scopes = read_bounded_json(path, 5 << 20, 'native-capture-expected-handoff', unique_keys=True)
    require(isinstance(scopes, dict) and set(scopes) == {'before', 'after'}, 'native-capture-handoff-scopes')
    scopes = {label: parser_scope_pool_ids(pools) for label, pools in scopes.items()}
    require(scopes['before'] != scopes['after'], 'native-capture-handoff-scopes')
    return scopes


def scope_handoff_pins(scopes):
    return {label: canonical_json_digest(pools) for label, pools in scopes.items()} if scopes is not None else None


def verify_publication_journal(records, observations, chain, *, label='handoff'):
    error = f'native-capture-{label}-journal'
    require(isinstance(records, list) and len(records) == len(observations) == 2, error)
    for record, observation in zip(records, observations, strict=True):
        reference = observation['snapshot_ref']
        record_id = f"{chain}/{reference['online_generation']}/{reference['journal_seq']}"
        require(reference['block']['chain_key'] == chain and record['reference'] == reference
                and record['kind'] == 'ONLINE_BASELINE_COMMIT' and record['record_id'] == record_id
                and canonical_json_digest(record['pools']) == record['payload_hash'],
                f'{error}-binding')


def publication_digest(value):
    return is_hex(value) and value != '0' * 64


def publication_account_state(state):
    return (isinstance(state, dict) and set(state) == {'scope_sha256', 'state_sha256'}
            and all(publication_digest(value) for value in state.values()))


def verify_committed_observations(observations, *, captured=False):
    error = 'native-capture-publication-witness'
    require(isinstance(observations, list) and len(observations) == 2, error)
    metadata = {'observation_method'} if captured else set()
    for row in observations:
        require(isinstance(row, dict) and set(row) - metadata == {'snapshot_ref', 'owner_source'}
                and isinstance(row['owner_source'], dict) and isinstance(row['snapshot_ref'], dict), error)
        block = row['snapshot_ref'].get('block')
        witness = row['owner_source'].get('finalized_witness')
        require(isinstance(block, dict) and isinstance(witness, dict) and publication_digest(witness.get('source_sha256'))
                and type(witness.get('parent_slot')) is int and type(witness.get('slot')) is int
                and type(block.get('number_or_slot')) is int
                and 0 <= witness['parent_slot'] < witness['slot'] == block['number_or_slot'] < 1 << 64
                and all(isinstance(block.get(key), str) and block[key] for key in ('hash', 'parent_hash'))
                and witness.get('blockhash') == block['hash']
                and witness.get('previous_blockhash') == block['parent_hash'], error)
    old, new = (row['owner_source'] for row in observations)
    error = 'native-capture-publication-lineage'
    # Only the original projection omitted all four fields on both sides.
    legacy = all(key not in source for source in (old, new) for key in LINEAGE_FIELDS)
    for source in (old, new):
        require(isinstance(source.get('source_id'), str) and re.fullmatch(r'[a-zA-Z0-9_-]{1,128}', source['source_id'])
                and isinstance(source.get('session_id'), str) and re.fullmatch(r'[a-zA-Z0-9-]{1,128}', source['session_id'])
                and type(source.get('bank_id')) is int and 0 <= source['bank_id'] < 1 << 64
                and all(type(source.get(key)) is int and 0 < source[key] < 1 << 64
                        for key in ('wal_generation', 'wal_cursor'))
                and all(publication_digest(source.get(key))
                        for key in ('manifest_sha256', 'catalog_identity', 'wal_record_sha256')), error)
        if not legacy:
            require(source.get('proto_commit') == PROJECTION_SCHEMA_COMMIT
                    and all(type(source.get(key)) is int and 0 < source[key] < 1 << 64
                            for key in ('manifest_bytes', 'catalog_revision'))
                    and publication_account_state(source.get('bank_account_state')), error)
    if not legacy:
        # Discovery may change the effective catalog at the same operator revision.
        require(old['catalog_revision'] <= new['catalog_revision']
                and (old['catalog_identity'] != new['catalog_identity']
                     or old['catalog_revision'] == new['catalog_revision']), error)


def verify_committed_transition(before, after):
    error = 'native-capture-scope-handoff-origin'
    old, new = before['owner_source'], after['owner_source']
    proof = new['scope_transition']
    origin = proof.get('previous_native')
    require('scope_transition' not in old and isinstance(origin, dict)
            and type(proof.get('version')) is int and proof['version'] == 1
            and type(proof.get('shared_count')) is int and 0 < proof['shared_count'] < 1 << 64
            and all(publication_account_state(proof.get(key))
                    for key in ('previous_accounts', 'parent_accounts', 'shared_accounts'))
            and proof.get('previous_manifest_sha256') == old['manifest_sha256']
            and all(old[key] == origin.get(key)
                    for key in ('source_id', 'session_id', 'catalog_identity', 'wal_record_sha256'))
            and all(type(old.get(key)) is int and type(origin.get(key)) is int
                    and 0 <= old[key] == origin[key] < 1 << 64 for key in ('bank_id', 'wal_generation', 'wal_cursor')),
            error)
    if 'catalog_revision' in old:
        require(type(origin.get('catalog_revision')) is int and old['catalog_revision'] == origin['catalog_revision']
                and proof['previous_accounts'] == old['bank_account_state']
                and proof['parent_accounts']['scope_sha256'] == new['bank_account_state']['scope_sha256'], error)
    first, witness = proof.get('first_bank'), new['finalized_witness']
    previous = before['snapshot_ref']['block']
    first_hash = proof.get('first_bank_blockhash')
    require(isinstance(first, dict) and type(first.get('slot')) is int
            and type(first.get('bank_id')) is int and 0 <= first['bank_id'] < 1 << 64
            and proof.get('source_id') == new['source_id'] and proof.get('session_id') == new['session_id']
            and publication_digest(proof.get('first_manifest_sha256'))
            and isinstance(first_hash, str) and 32 <= len(first_hash) <= 44
            and first_hash not in (previous['hash'], previous['parent_hash'])
            and previous['number_or_slot'] < first['slot'] <= witness['slot'], error)
    try:
        raw_hash = b58decode(first_hash)
    except VerificationError as exc:
        raise VerificationError(error) from exc
    require(len(raw_hash) == 32 and any(raw_hash) and b58encode(raw_hash) == first_hash, error)
    # The first Bank in the new session need not be the first published Bank.
    if first['slot'] == witness['slot']:
        require(type(new.get('bank_id')) is int and first['bank_id'] == new['bank_id']
                and first_hash == witness['blockhash']
                and proof['first_manifest_sha256'] == new.get('manifest_sha256')
                and witness['parent_slot'] == previous['number_or_slot']
                and witness['previous_blockhash'] == previous['hash'], error)
    else:
        require(witness['parent_slot'] >= first['slot'] and first_hash != witness['blockhash']
                and (witness['parent_slot'] == first['slot']) == (witness['previous_blockhash'] == first_hash), error)


def committed_handoff_for_scope(receipt, chain, cursor, approved):
    require(isinstance(receipt, dict) and set(receipt) == {'observations', 'journal'},
            'native-capture-committed-handoff-shape')
    observations, records = receipt['observations'], receipt['journal']
    verify_committed_observations(observations)
    before, after = (row['snapshot_ref']['journal_seq'] for row in observations)
    require(type(before) is int and type(after) is int and 0 < before < after < 1 << 64 and after > cursor,
            'native-capture-committed-handoff-cursor')
    require(published_scope_handoff(*observations), 'native-capture-scope-handoff')
    verify_committed_transition(*observations)
    verify_publication_journal(records, observations, chain)
    witnessed = {}
    for label, observation, record in zip(('before', 'after'), observations, records, strict=True):
        pools = parser_scope_pool_ids([pool['pool_id'] for pool in record['pools']])
        require(canonical_json_digest(pools) == observation['snapshot_ref']['scope_hash'],
                'native-capture-live-exact-scope')
        witnessed[label] = pools
    if witnessed != approved:
        return after, [], []
    return after, [dict(row, observation_method='committed_scope_handoff') for row in observations], records


def verify_native_pair_continuity(observations):
    first, second = (row['snapshot_ref'] for row in observations)
    old, new = (row['owner_source'] for row in observations)
    require(all('scope_transition' not in source for source in (old, new))
            and consecutive_live_banks(first, second, allow_generation_advance=True)
            and old['catalog_identity'] == new['catalog_identity']
            and new['finalized_witness']['parent_slot'] == first['block']['number_or_slot'],
            'native-capture-bank-continuity')


def committed_native_bank_pair_for_scope(receipt, chain, cursor, approved):
    require(isinstance(receipt, dict) and set(receipt) == {'observations', 'journal'},
            'native-capture-committed-bank-pair-shape')
    observations, records = receipt['observations'], receipt['journal']
    verify_committed_observations(observations)
    sequence = observations[1]['snapshot_ref']['journal_seq']
    require(type(sequence) is int and 0 < sequence < 1 << 64, 'native-capture-bank-continuity')
    verify_native_pair_continuity(observations)
    verify_publication_journal(records, observations, chain, label='bank-pair')
    witnessed = []
    for observation, record in zip(observations, records, strict=True):
        pools = parser_scope_pool_ids([pool['pool_id'] for pool in record['pools']])
        require(canonical_json_digest(pools) == observation['snapshot_ref']['scope_hash'],
                'native-capture-live-exact-scope')
        witnessed.append(pools)
    if sequence <= cursor or approved is not None and any(pools != approved for pools in witnessed):
        return max(sequence, cursor), [], []
    return sequence, [dict(row, observation_method='committed_native_bank_pair') for row in observations], records


def capture_parser_banks(parser, config, archives, log, timeout, *, expected_scope=None, expected_handoff=None,
                         tls_context=None):
    owner = read_bounded_json(config, 4 << 20, 'native-capture-owner-config')
    chain = owner['chains'][0]['key']
    api = owner['api']
    owner_url = ('https://' if tls_context is not None else 'http://') + api['listen']
    transport = {} if tls_context is None else {'tls_context': tls_context}

    def seal(observe, observations):
        return capture_sealed_archive(
            parser, config, archives, log, timeout, observe, observations,
            scope_handoff=expected_handoff is not None, allow_generation_advance=True, **transport)

    return _capture_parser_banks(chain, owner_url, api['auth_token'], seal, expected_scope, expected_handoff,
                                 0, **transport)


def capture_deployed_parser_banks(chain, archives, timeout, *, read_owner, expected_scope=None,
                                  expected_handoff=None, after_sequence=0, expected_end=None):
    """Read native publications and sealed archives without starting or stopping the owner."""
    from contextlib import nullcontext

    require(type(after_sequence) is int and 0 <= after_sequence < 1 << 64
            and 1 <= timeout <= 3600 and callable(read_owner)
            and (expected_scope is None or expected_handoff is None)
            and (expected_end is None or expected_handoff is None), 'native-capture-deployed-arguments')

    def seal(observe, observations):
        return _capture_sealed_archive(
            archives, timeout, None, None, nullcontext(), observe, observations,
            scope_handoff=expected_handoff is not None, allow_generation_advance=True, read_owner=read_owner)

    return _capture_parser_banks(chain, None, None, seal, expected_scope, expected_handoff, after_sequence,
                                 expected_end=expected_end, read_owner=read_owner)


def _capture_parser_banks(chain, owner_url, token, seal, expected_scope, expected_handoff, after_sequence, *,
                          expected_end=None,
                          **transport):
    from r01_public_catalog_solana_process import read_http

    allow_legacy = not transport
    observations = []
    publication_records = []
    prior_observations = []
    last_sequence = 0
    handoff_cursor = after_sequence
    committed_handoff_supported = expected_handoff is not None
    native_pair_cursor = after_sequence
    native_pair_supported = expected_handoff is None
    scope_pin = canonical_json_digest(expected_scope) if expected_scope is not None else None
    handoff_pins = ({canonical_json_digest(pool_ids): pool_ids for pool_ids in expected_handoff.values()}
                    if expected_handoff is not None else {})

    def observe(deadline):
        nonlocal last_sequence, handoff_cursor, committed_handoff_supported, native_pair_cursor, native_pair_supported
        if len(observations) == 2:
            return
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            return
        if committed_handoff_supported:
            receipt = read_committed_scope_handoff(owner_url, token, chain, handoff_cursor,
                                                   min(remaining, 3), **transport)
            if receipt is SCOPE_HANDOFF_ROUTE_UNAVAILABLE:
                require(allow_legacy, 'native-capture-owner-kafka-publication-route')
                committed_handoff_supported = False
            else:
                if receipt is not None and receipt is not RETRY_RETAINED_BANK:
                    handoff_cursor, published, records = committed_handoff_for_scope(
                        receipt, chain, handoff_cursor, expected_handoff)
                    if published and published[0]['snapshot_ref']['journal_seq'] > after_sequence:
                        observations.extend(published)
                        publication_records.extend(records)
                return
        if native_pair_supported:
            ending = expected_end['journal_seq'] if expected_end is not None else None
            receipt = read_committed_native_bank_pair(owner_url, token, chain, min(remaining, 3),
                                                      ending=ending, **transport)
            if receipt is NATIVE_BANK_PAIR_ROUTE_UNAVAILABLE:
                require(allow_legacy, 'native-capture-owner-kafka-publication-route')
                native_pair_supported = False
            else:
                if receipt is not None and receipt is not RETRY_RETAINED_BANK:
                    sequence, published, records = committed_native_bank_pair_for_scope(
                        receipt, chain, native_pair_cursor, expected_scope)
                    if expected_end is None:
                        native_pair_cursor = sequence
                    else:
                        require(published and published[-1]['snapshot_ref'] == expected_end,
                                'native-capture-bank-pair-end')
                    if published and published[0]['snapshot_ref']['journal_seq'] > after_sequence:
                        observations[:] = published
                        publication_records[:] = records
                return
        baseline = f'{owner_url}/internal/chains/{chain}/baseline'
        response = read_http(baseline, token, timeout=min(remaining, 3))
        if response.get('http_status') != 200:
            return
        snapshot = response['body']
        reference = snapshot['reference']
        if reference['journal_seq'] <= last_sequence:
            return
        last_sequence = reference['journal_seq']
        if scope_pin is not None:
            if reference['scope_hash'] != scope_pin:
                observations.clear()
                return
            require(parser_scope_pool_ids([pool['pool_id'] for pool in snapshot['pools']]) == expected_scope,
                    'native-capture-live-exact-scope')
        source = json.loads(snapshot['source'])
        require(source.get('kind') == 'YELLOWSTONE_INDEPENDENT_VERSIONED_BANK'
                and isinstance(source.get('finalized_witness'), dict), 'native-capture-publication-witness')
        source_fields = ('source_id', 'session_id', 'bank_id', 'wal_generation', 'wal_cursor',
                         'wal_record_sha256', 'manifest_sha256', 'catalog_identity', 'finalized_witness')
        row = {'snapshot_ref': reference, 'owner_source': {field: source[field] for field in source_fields}}
        for field in LINEAGE_FIELDS:
            if field in source:
                row['owner_source'][field] = source[field]
        if expected_handoff is not None:
            pools = handoff_pins.get(reference['scope_hash'])
            if pools is None:
                return
            require(parser_scope_pool_ids([pool['pool_id'] for pool in snapshot['pools']]) == pools,
                    'native-capture-live-exact-scope')
            if pools == expected_handoff['before']:
                prior_observations.append(row)
                del prior_observations[:-16]
                return
            row['owner_source']['scope_transition'] = source.get('scope_transition')
            before = next((prior for prior in reversed(prior_observations) if published_scope_handoff(prior, row)), None)
            if before is not None:
                verify_committed_observations([before, row])
                verify_committed_transition(before, row)
                remaining = deadline - time.monotonic()
                require(remaining > 0, 'native-capture-seal-timeout')
                journal = baseline.removesuffix('/baseline') + '/journal'
                after = before['snapshot_ref']['journal_seq'] - 1
                response = read_http(f'{journal}?after={after}', token, timeout=min(remaining, 3))
                require(response.get('http_status') == 200 and isinstance(response.get('body'), list),
                        'native-capture-handoff-journal')
                for observation in (before, row):
                    records = [record for record in response['body'] if record['reference'] == observation['snapshot_ref']]
                    require(len(records) == 1 and records[0]['kind'] == 'ONLINE_BASELINE_COMMIT',
                            'native-capture-handoff-journal')
                    publication_records.append(records[0])
                verify_publication_journal(publication_records, (before, row), chain)
                observations.extend((before, row))
            return
        if observations and not consecutive_live_banks(observations[-1]['snapshot_ref'], reference,
                                                       allow_generation_advance=True):
            observations.clear()
        observations.append(row)
        if len(observations) == 2:
            verify_committed_observations(observations)
            verify_native_pair_continuity(observations)

    sealed = seal(observe, observations)
    return sealed, observations, publication_records


def quote_route_commitment(quote):
    routes = quote.get('routes')
    require(isinstance(routes, list) and routes, 'native-capture-live-offline-routes')
    if quote['kind'] == 'EXACT_IN':
        routes = [{'amount_in': route['amount_in'], 'amount_out': route['amount_out'],
                   'tokens': route['path']['tokens'], 'edges': route['path']['edges']}
                  for route in routes]
    return canonical_json_digest(routes)


def compare_live_archived_quotes(observation, offline):
    live_quotes = observation['quotes']
    require(observation['snapshot_ref']['block'] == offline['block']
            and observation['snapshot_ref']['scope_hash'] == offline['scope_hash']
            and len(live_quotes) == len(offline['estimates']), 'native-capture-live-offline-bank-binding')
    comparisons = []
    for live, estimate in zip(live_quotes, offline['estimates']):
        require(live.get('snapshotRef') == observation['snapshot_ref']
                and live.get('estimateOnly') is True
                and live.get('searchPolicyHash') == offline['search_policy_hash']
                and estimate.get('searchPolicyHash', offline['search_policy_hash']) == offline['search_policy_hash']
                and live['kind'] == estimate['kind'], 'native-capture-live-offline-policy-binding')
        fields = ('consumedIn', 'refund', 'grossBuyAmount') if live['kind'] == 'EXACT_IN' else (
            'requiredSellAmount', 'buyAmount', 'grossBuyAmount', 'outputSurplus')
        if offline.get('estimate_request_binding_version') == 1:
            fields += ('sellToken', 'buyToken')
            if live['kind'] == 'EXACT_OUT':
                fields += ('inputBudget', 'maxSellAmount', 'unusedInputBudget', 'refund')
        require(all(live[field] == estimate[field] for field in fields), 'native-capture-live-offline-amounts')
        comparison = {'kind': live['kind'], 'amounts': {field: live[field] for field in fields},
                      'live_quote_sha256': canonical_json_digest(live),
                      'archived_estimate_sha256': canonical_json_digest(estimate)}
        if offline.get('estimate_request_binding_version') == 1:
            live_routes = quote_route_commitment(live)
            archived_routes = quote_route_commitment(estimate)
            comparison.update(live_routes_sha256=live_routes, archived_routes_sha256=archived_routes,
                              routes_match=live_routes == archived_routes)
        comparisons.append(comparison)
    return {'block': offline['block'], 'scope_hash': offline['scope_hash'],
            'request_sha256': offline['request_sha256'], 'search_policy_hash': offline['search_policy_hash'],
            'cases': comparisons}


def attach_live_archived_comparison(result, binary, config, requests, live_quotes, *, expected_sha256=None):
    from quote_window_coverage import observed_quote_coverage

    exported = read_bounded_json(live_quotes, 16 << 20, 'native-capture-live-quotes',
                                 expected_sha256=expected_sha256)
    request_digest = canonical_json_digest(archived_quote_requests(requests))
    require(isinstance(exported, dict) and exported.get('request_sha256') == request_digest
            and isinstance(exported.get('banks'), list) and len(exported['banks']) == 2,
            'native-capture-live-quotes-binding')
    selected = result['owner_replay']['bank_evidence']['selected']
    matches = [observation for observation in exported['banks']
               if observation['snapshot_ref']['block'] == selected['block']
               and observation['snapshot_ref']['scope_hash'] == selected['scope_hash']
               and observation['snapshot_ref']['adapter_set_hash'] == selected['adapter_set_hash']]
    require(len(matches) == 1, 'native-capture-live-bank-not-sealed')
    offline = replay_archived_quotes(binary, config, requests, result)
    result['live_archived_comparison'] = compare_live_archived_quotes(matches[0], offline)
    result['archived_wallet_free_quotes'] = offline
    result['live_router_quotes'] = exported['banks']
    result['observed_quote_coverage'] = observed_quote_coverage({'live_router_quotes': exported['banks']})


def require_independent_witness(source_endpoint, witness_endpoint):
    def authority(url):
        parsed = urllib.parse.urlsplit(url)
        require(parsed.scheme in ('https', 'http') and parsed.hostname, 'native-capture-witness-address')
        return parsed.hostname.rstrip('.').lower(), parsed.port or (443 if parsed.scheme == 'https' else 80)

    require(authority(witness_endpoint) != authority(source_endpoint), 'native-capture-witness-address')


def mainnet_endpoint_operator(endpoint, *, witness=False):
    error = 'native-capture-mainnet-witness-address'
    require(isinstance(endpoint, str) and endpoint.isascii()
            and all(32 < ord(char) < 127 and char != '\\' for char in endpoint), error)
    try:
        url = urllib.parse.urlsplit(endpoint)
        port = url.port
    except ValueError as cause:
        raise VerificationError(error) from cause
    host = (url.hostname or '').rstrip('.')
    require(host and '%' not in host and port != 0 and url.scheme in ('http', 'https'), error)
    if witness:
        require(url.scheme == 'https' and url.username is None and url.password is None and '#' not in endpoint,
                error)
    try:
        address = ipaddress.ip_address(host)
    except ValueError:
        # Reject legacy number spellings that URL clients can reinterpret as IP literals.
        tail = host.rsplit('.', 1)[-1]
        require(not tail.isdecimal() and not (tail.startswith('0x')
                and all(char in '0123456789abcdef' for char in tail[2:])), error)
        require(not witness or not (host == 'localhost' or host.endswith('.localhost')), error)
        return known_rpc_operator(host)
    if isinstance(address, ipaddress.IPv6Address) and address.ipv4_mapped is not None:
        address = address.ipv4_mapped
    require(not witness or not (address.is_loopback or address.is_unspecified), error)
    return str(address)


def require_parser_witness_independence(chain, source, witness, owner_rpc_urls=()):
    owner_endpoints = [source['endpoint'], *(row['endpoint'] for row in source.get('failover_sources', [])),
                       *owner_rpc_urls]
    if chain != 'solana:mainnet-beta':
        for endpoint in owner_endpoints:
            require_independent_witness(endpoint, witness)
        return
    witness_operator = mainnet_endpoint_operator(witness, witness=True)
    owner_operators = {mainnet_endpoint_operator(endpoint) for endpoint in owner_endpoints}
    require(witness_operator not in owner_operators, 'native-capture-mainnet-witness-not-independent')


def parser_capture_sources(stream):
    failovers = stream.get('failover_sources', [])
    require(isinstance(failovers, list) and len(failovers) <= 7, 'native-capture-configured-sources')
    sources = {}
    for source in (stream, *failovers):
        require(isinstance(source, dict), 'native-capture-configured-sources')
        source_id, endpoint = source.get('source_id'), source.get('endpoint')
        require(isinstance(source_id, str) and source_id and source_id not in sources
                and isinstance(endpoint, str) and endpoint, 'native-capture-configured-sources')
        sources[source_id] = digest(endpoint.encode())
    return sources


def parser_capture_source_pin(sources, source_id):
    require(isinstance(source_id, str) and source_id in sources, 'native-capture-owner-identity')
    return {'source_id': source_id, 'endpoint_sha256': sources[source_id]}


def record_captured_bank(directory, bank, chain, source_id, report_file, parser_sources=None):
    commit = bank.receipt['commit']
    require(commit['chain'] == chain, 'native-capture-owner-identity')
    if parser_sources is None:
        require(commit['source_id'] == source_id, 'native-capture-owner-identity')
        source_pin = None
    else:
        selected = bank.report['bank_evidence']['selected']
        source_pin = parser_capture_source_pin(parser_sources, selected.get('source_id'))
        # The segment's terminal commit can come from a later source/session.
        terminal_source = bank.report['banks'][-1].get('source_id')
        require(commit['source_id'] == terminal_source and terminal_source in parser_sources,
                'native-capture-owner-identity')
    encoded = json.dumps(bank.report, ensure_ascii=False, separators=(',', ':')).encode('utf-8')
    require(len(encoded) <= MAX_OWNER_REPORT_BYTES, 'native-capture-owner-report-size')
    (directory / report_file).write_bytes(encoded)
    pin = {'segment': str(bank.segment.relative_to(directory)), 'chain': chain, 'slot': bank.slot,
           'blockhash': bank.blockhash, 'archive_checksum': bank.receipt['checksum'],
           'terminal_slot': commit['bank']['slot'], 'terminal_blockhash': commit['blockhash'],
           'owner_report_sha256': digest(encoded)}
    if source_pin is not None:
        pin['selected_source'] = source_pin
    return pin


def captured_bank_pin(capture):
    return capture['archive_checksum'], capture['chain'], capture['slot'], capture['blockhash']


def read_captured_bank(directory, capture, report_file):
    expected = capture['owner_report_sha256']
    require(isinstance(expected, str) and len(expected) == 64, 'native-capture-owner-report-pin')
    return read_bounded_json(directory / report_file, MAX_OWNER_REPORT_BYTES,
                             'native-capture-owner-report', expected_sha256=expected)


def finish_captured_bank(result, binary, router_config, requests, capture, directory):
    if capture.get('live_router', True):
        attach_live_archived_comparison(
            result, binary, directory / 'live-router' / 'config-test.yaml', requests,
            directory / 'live-router-quotes.json', expected_sha256=capture.get('live_quotes_sha256'))
    attach_quote_replays(result, binary, router_config, requests, native_route=True)
    require(result['router_offline_quotes']['request_sha256'] == capture['request_sha256'],
            'native-capture-request-binding')


def attach_consecutive_predecessor(result, predecessor):
    parent, child = result['live_router_quotes']
    first = predecessor['owner_replay']['bank_evidence']['selected']['block']
    second = result['owner_replay']['bank_evidence']['selected']
    require(parent['snapshot_ref']['block'] == first and child['snapshot_ref']['block'] == second['block']
            and second['parent_bank']['slot'] == first['number_or_slot']
            and consecutive_live_banks(parent['snapshot_ref'], child['snapshot_ref']),
            'native-capture-bank-continuity')
    predecessor.pop('live_router_quotes')
    predecessor.pop('observed_quote_coverage')
    result['consecutive_predecessor'] = predecessor


CAPTURE_BUILD_HASH_FIELDS = ('manifest_sha256', 'rust_parser_sha256', 'rust_source_evidence_sha256',
                             'owner_config_sha256', 'catalog_sha256')


def parser_capture_build(capture):
    if 'owner_build' not in capture:
        return None
    build = capture['owner_build']
    require(isinstance(build, dict) and set(build) == {*CAPTURE_BUILD_HASH_FIELDS, 'source_commit'}
            and all(is_hex(build[field]) for field in CAPTURE_BUILD_HASH_FIELDS)
            and (is_hex(build['source_commit'], 40) or is_hex(build['source_commit'], 64)),
            'native-capture-owner-build')
    return build


def parser_capture_build_inputs(config):
    return dict(
        owner_config_sha256=digest(read_bounded_bytes(config, 4 << 20, 'native-capture-owner-config', no_follow=True)),
        catalog_sha256=digest(read_bounded_bytes(config.parent / 'catalog.json', 32 << 20,
                                                'native-capture-catalog', no_follow=True)),
    )


def pinned_owner_transport(directory, capture, owner, build):
    metadata = capture.get('owner_transport')
    if metadata is None:
        return None
    require(build is not None and isinstance(metadata, dict)
            and set(metadata) == {'version', 'approval_sha256', 'approval_parent', 'topic_sha256'}
            and type(metadata['version']) is int and metadata['version'] == 1
            and all(is_hex(metadata[key]) and metadata[key] != '0' * 64 for key in ('approval_sha256', 'topic_sha256'))
            and isinstance(metadata['approval_parent'], str) and len(metadata['approval_parent']) <= 4096
            and '\0' not in metadata['approval_parent'] and Path(metadata['approval_parent']).is_absolute(),
            'native-capture-owner-transport-metadata')
    raw = read_bounded_bytes(directory / 'owner-transport.json', OWNER_TRANSPORT_MAX_BYTES,
                             'native-capture-owner-transport', no_follow=True)
    require(digest(raw) == metadata['approval_sha256'], 'native-capture-owner-transport-pin')
    plan = resolved_owner_transport(read_owner_transport(raw, capture['chain']), Path(metadata['approval_parent']))
    chains, api, journal = owner['chains'], owner['api'], owner['journal']
    require(isinstance(chains, list) and len(chains) == 1 and chains[0]['key'] == plan['chain_key']
            and chains[0]['owner_service'] == 'chain-parser-rust'
            and chains[0]['assignment_version'] == plan['owner_assignment_version']
            and all(journal[key] == value for key, value in plan['journal'].items())
            and owner['control'] == plan['control'] and api['tls'] == plan['api_tls']
            and re.fullmatch(r'127\.0\.0\.1:[1-9][0-9]{0,4}', api['listen'])
            and metadata['topic_sha256'] == digest(plan['approved_topic'].encode('ascii')),
            'native-capture-owner-transport-config-binding')
    return metadata


@contextmanager
def offline_native_config(config, owner, chain, owner_transport):
    if owner_transport is None:
        yield config
        return
    from configuration import config_for, save_config

    with tempfile.TemporaryDirectory(prefix='solana-native-audit-') as temporary:
        root = Path(temporary)
        local = config_for('chain-parser-rust', root, secrets.token_urlsafe(32), 1)
        projected = copy.deepcopy(owner)
        projected['api'] = local['api']
        projected['journal'].update(transport='http-development', kafka=local['journal']['kafka'])
        projected['control'] = local['control']
        projected['yellowstone'][chain]['catalog_file'] = str(config.parent / 'catalog.json')
        yield save_config(root, projected)


def parser_capture_witness_digests(result):
    digests = {}
    for label, bank in (('predecessor', result['consecutive_predecessor']), ('terminal', result)):
        records = bank.get('rpc_witness')
        require(isinstance(records, dict) and set(records) == {'genesis', 'block'}
                and all(isinstance(row, dict) and is_hex(row.get('raw_response_sha256'))
                        for row in records.values()), 'native-capture-witness-response-digests')
        digests[label] = {kind: record['raw_response_sha256'] for kind, record in records.items()}
    return digests


def verify_archive_account_boundary(offline, report, source):
    key = 'bank_account_boundary'
    comparable = offline
    if key in offline and key not in report:
        # Captures predating the boundary field keep their original report bytes.
        comparable = {name: value for name, value in offline.items() if name != key}
    require(comparable == report, 'native-capture-owner-offline-report-conflict')
    if key not in offline:
        return None
    boundary = offline[key]
    require(isinstance(boundary, dict) and set(boundary) == {'parent_state', 'bank_state'}
            and all(isinstance(state, dict) and set(state) == {'scope_sha256', 'state_sha256'}
                    and all(is_hex(value) for value in state.values()) for state in boundary.values())
            and ('bank_account_state' not in source or source['bank_account_state'] == boundary['bank_state']),
            'native-capture-bank-account-boundary')
    return boundary


def verify_parser_capture(directory, auditor, witness_endpoint, config, capture, *, offline_witness=False,
                          expected_scope=None, expected_handoff=None):
    require(auditor is not None and auditor.is_file() and os.access(auditor, os.X_OK),
            'native-capture-parser-only-auditor-required')
    require(capture.get('mode') == 'parser-only' and capture.get('witness_transaction_metadata') is True,
            'native-capture-parser-only-version')
    handoff = expected_handoff
    require(capture.get('scope_handoff') == scope_handoff_pins(handoff) and (handoff is None or expected_scope is None),
            'native-capture-handoff-scope-pin')
    build = parser_capture_build(capture)
    build_inputs = {}
    if build is not None:
        build_inputs = parser_capture_build_inputs(config)
        require(all(build[key] == value for key, value in build_inputs.items()), 'native-capture-build-input-changed')
    owner = read_bounded_json(config, 4 << 20, 'native-capture-owner-config',
                              expected_sha256=build_inputs.get('owner_config_sha256'), no_follow=build is not None)
    attached = 'deployed_owner' in capture
    if attached:
        require(build is not None and 'owner_transport' not in capture
                and isinstance(capture['deployed_owner'], dict) and set(capture['deployed_owner']) == {'sha256'}
                and is_hex(capture['deployed_owner']['sha256']), 'native-deployed-attachment-pin')
        require(file_identity(auditor.resolve(strict=True))['sha256'] == build['rust_source_evidence_sha256'],
                'native-deployed-auditor-pin')
    legacy_transport = pinned_owner_transport(directory, capture, owner, build)
    stream = owner['yellowstone'][capture['chain']]
    if build is not None:
        require(stream.get('catalog_file') == 'catalog.json', 'native-capture-owner-build-catalog')
    publication_rpc = stream.get('finalized_witness_rpc_urls')
    require(stream.get('require_native_receipt_details_witness') is True
            and isinstance(publication_rpc, list) and len(publication_rpc) == 1
            and (attached or digest(publication_rpc[0].encode()) == capture['publication_witness_sha256'])
            and digest(stream['endpoint'].encode()) == capture['source_fingerprint'],
            'native-capture-publication-witness-config')
    owner_rpc_urls = ()
    if capture['chain'] == 'solana:mainnet-beta':
        owner_chains = [row for row in owner['chains'] if row['key'] == capture['chain']]
        require(len(owner_chains) == 1, 'native-capture-owner-chain-config')
        owner_rpc_urls = owner_chains[0]['rpc_urls']
    require_parser_witness_independence(capture['chain'], stream, publication_rpc[0], owner_rpc_urls)
    retained = None
    retained_rpc_responses_bound = False
    if offline_witness:
        require(witness_endpoint is None, 'native-capture-witness-mode')
        has_witness_digests = 'rpc_witness_response_sha256' in capture
        retained = read_bounded_json(directory / 'evidence.json', MAX_PARSER_CAPTURE_EVIDENCE_BYTES,
                                     'native-capture-retained-witness',
                                     unique_keys=build is not None or has_witness_digests)
        require(isinstance(retained, dict) and retained.get('capture') == capture
                and isinstance(retained.get('consecutive_predecessor'), dict),
                'native-capture-retained-witness-binding')
        if has_witness_digests:
            require(parser_capture_witness_digests(retained) == capture['rpc_witness_response_sha256'],
                    'native-capture-retained-witness-response-digest')
            retained_rpc_responses_bound = True
    else:
        require(witness_endpoint is not None, 'native-capture-witness-mode')
        if attached:
            from parser_solana_deployed import origin_of

            require(digest(witness_endpoint.encode()) == capture['publication_witness_sha256']
                    and origin_of(witness_endpoint) == origin_of(publication_rpc[0]), 'native-deployed-witness-pin')
        require_parser_witness_independence(capture['chain'], stream, witness_endpoint, owner_rpc_urls)
    observations = capture['published_banks']
    require(isinstance(observations, list) and len(observations) == 2, 'native-capture-bank-continuity')
    verify_committed_observations(observations, captured=True)
    observation_method = observations[0].get('observation_method')
    native_pair = observation_method == 'committed_native_bank_pair'
    require(observation_method == observations[1].get('observation_method')
            and (observation_method is None or handoff is not None and observation_method == 'committed_scope_handoff'
                 or handoff is None and native_pair)
            and native_pair == ('bank_pair_journal_sha256' in capture),
            'native-capture-publication-observation-method')
    if legacy_transport is not None or attached:
        require(observation_method == ('committed_scope_handoff' if handoff is not None else 'committed_native_bank_pair'),
                'native-capture-owner-kafka-publication-route')
    if handoff is not None:
        transition = read_bounded_json(directory / 'handoff-certificate.json', MAX_OWNER_REPORT_BYTES,
                                       'native-capture-handoff-certificate',
                                       expected_sha256=capture['handoff_certificate_sha256'])
        before, after = observations
        after_source = dict(after['owner_source'], scope_transition=transition)
        observations = [before, dict(after, owner_source=after_source)]
        require(published_scope_handoff(*observations), 'native-capture-scope-handoff')
        verify_committed_transition(*observations)
    else:
        verify_native_pair_continuity(observations)
    sources = parser_capture_sources(stream)
    has_source_pins = 'selected_source' in capture
    require(has_source_pins == ('selected_source' in capture['predecessor']), 'native-capture-owner-source-pin')
    records = None
    if handoff is not None or native_pair:
        label = 'bank-pair' if native_pair else 'handoff'
        pin = 'bank_pair_journal_sha256' if native_pair else 'handoff_journal_sha256'
        require(is_hex(capture.get(pin)), f'native-capture-{label}-journal-pin')
        records = read_bounded_json(directory / f'{label}-journal.json',
                                    MAX_PUBLICATION_PAIR_BYTES if native_pair else MAX_OWNER_REPORT_BYTES,
                                    f'native-capture-{label}-journal', expected_sha256=capture[pin],
                                    unique_keys=native_pair or attached, no_follow=native_pair or attached)
        verify_publication_journal(records, observations, capture['chain'], label=label)
    attachment_transport = None
    if attached:
        from parser_solana_deployed import verify_attachment

        attachment_transport = verify_attachment(directory, capture, owner, build, observations, records,
                                                 expected_scope, expected_handoff)
    with offline_native_config(config, owner, capture['chain'], legacy_transport) as audited_config:
        audited_first, audited_second = audit_native_archive_pair(auditor, audited_config, directory, capture['chain'],
                                                                 capture['predecessor'], capture,
                                                                 scope_handoff=handoff is not None)

    def verify(pin, report_file, observation, retained_bank, offline, pool_scope):
        coordinates = captured_bank_pin(pin)
        report = read_captured_bank(directory, pin, report_file)
        reference, source = observation['snapshot_ref'], observation['owner_source']
        boundary = verify_archive_account_boundary(offline, report, source)
        evidence, selected, block = owner_bank_at_pin(report, *coordinates)
        terminal = report['banks'][-1]
        require((terminal['bank']['slot'], terminal['blockhash']) == (pin['terminal_slot'], pin['terminal_blockhash']),
                'native-capture-terminal-pin')
        parser_capture_source_pin(sources, terminal.get('source_id'))
        terminal_witness = report.get('finalized_witness')
        require(isinstance(terminal_witness, dict)
                and terminal_witness['source_sha256'] == capture['publication_witness_sha256'],
                'native-capture-terminal-finality-witness')
        source_pin = parser_capture_source_pin(sources, source.get('source_id'))
        if has_source_pins:
            require(pin['selected_source'] == source_pin, 'native-capture-owner-source-pin')
        else:
            require(source_pin['source_id'] == stream['source_id'], 'native-capture-owner-source-pin')
        publication_witness = source['finalized_witness']
        require(block == reference['block'] and selected['scope_hash'] == reference['scope_hash']
                and selected['adapter_set_hash'] == reference['adapter_set_hash']
                and bank_matches_publication(evidence, selected, source), 'native-capture-owner-publication-binding')
        require(publication_witness['source_sha256'] == capture['publication_witness_sha256']
                and publication_witness['slot'] == block['number_or_slot']
                and publication_witness['blockhash'] == block['hash']
                and publication_witness['parent_slot'] == selected['parent_bank']['slot']
                and publication_witness['previous_blockhash'] == block['parent_hash'],
                'native-capture-publication-witness-binding')
        if selected['bank'] == terminal['bank'] and block['hash'] == terminal['blockhash']:
            require(publication_witness == terminal_witness, 'native-capture-terminal-finality-witness')
        witness = native_receipt_witness(report)
        require(witness is not None and witness.get('ordered_receipt_details_sha256') is not None,
                'native-capture-parser-only-v5-receipt-witness-required')
        pool_ids = parser_scope_pool_ids([pool['pool_id'] for pool in selected['pools']])
        require(canonical_json_digest(pool_ids) == selected['scope_hash'], 'native-capture-scope-pool-digest')
        if pool_scope is not None:
            require(pool_ids == pool_scope, 'native-capture-archived-exact-scope')
        if retained_bank is None:
            result = verify_native_report(report, *coordinates, witness_endpoint, transaction_metadata=True,
                                          allow_witness_redirects=False)
        else:
            records = retained_bank.get('rpc_witness')
            require(retained_bank.get('owner_replay') == report
                    and retained_bank.get('publication_witness') == publication_witness
                    and isinstance(records, dict) and set(records) == {'genesis', 'block'},
                    'native-capture-retained-witness-binding')
            record_fields = {'method', 'params', 'observed_at', 'http_status', 'raw_response_sha256',
                             'raw_response_base64', 'response', 'endpoint_fingerprint'}
            max_encoded = 4 * ((MAX_RPC_RESPONSE_BYTES + 2) // 3)
            require(all(isinstance(row, dict) and set(row) == record_fields
                        and row['endpoint_fingerprint'] == capture['publication_witness_sha256']
                        and isinstance(row['response'], dict) and isinstance(row['raw_response_base64'], str)
                        and len(row['raw_response_base64']) <= max_encoded for row in records.values()),
                    'native-capture-retained-witness-source')
            proof = verify_archived_bank_witness(report, *coordinates, records['genesis'], records['block'],
                                                 transaction_metadata=True)
            result = {'verification': proof, 'owner_replay': report, 'rpc_witness': records}
        result['publication_witness'] = publication_witness
        result['verification']['offline_archive_verified'] = True
        result['verification']['rpc_witness_mode'] = 'retained' if retained_bank is not None else 'fresh'
        result['verification']['retained_rpc_responses_bound'] = retained_rpc_responses_bound
        result['verification']['selected_source'] = source_pin
        result['verification']['pool_ids'] = pool_ids
        if boundary is not None:
            result['verification']['bank_account_boundary'] = boundary
        if pool_scope is not None:
            result['verification']['exact_scope_set'] = True
        return result, evidence, selected

    retained_predecessor = retained['consecutive_predecessor'] if retained is not None else None
    first_scope, second_scope = ((handoff['before'], handoff['after']) if handoff is not None
                                 else (expected_scope, expected_scope))
    predecessor, first_evidence, first = verify(capture['predecessor'], 'owner-bank-predecessor.json',
                                                observations[0], retained_predecessor, audited_first, first_scope)
    result, second_evidence, second = verify(capture, 'owner-bank.json', observations[1], retained, audited_second,
                                             second_scope)
    if records is not None:
        for record, selected in zip(records, (first, second), strict=True):
            require(sorted(record['pools'], key=lambda pool: pool['pool_id'])
                    == sorted(selected['pools'], key=lambda pool: pool['pool_id']),
                    f'native-capture-{label}-journal-binding')
    if handoff is None:
        require(first_evidence['catalog_identity'] == second_evidence['catalog_identity'],
                'native-capture-bank-continuity')
        result['verification'].update(scope='PARSER_ONLY_CONSECUTIVE_FROZEN_BANKS_WITH_FINALIZED_RPC_RECEIPT_WITNESSES',
                                      parent_account_state_verified=True)
        if native_pair:
            result['verification'].update(journal_publications_verified=True, publication_observation=observation_method)
    else:
        anchors = [bank for bank in result['owner_replay']['banks'] if bank.get('scope_transition')
                   and all(bank[field] == second[field] for field in ('session_id', 'wal_generation'))
                   and bank['cursor']['sequence'] <= second['cursor']['sequence']]
        require(len(anchors) == 1
                and anchors[0]['scope_transition'] == observations[1]['owner_source']['scope_transition'],
                'native-capture-handoff-certificate-binding')
        anchor, = anchors
        result['verification'].update(
            scope='PARSER_ONLY_FROZEN_BANK_SCOPE_HANDOFF_WITH_FINALIZED_RPC_RECEIPT_WITNESSES',
            scope_handoff_verified=True, handoff_anchor_slot=anchor['bank']['slot'],
            handoff_anchor_blockhash=anchor['blockhash'], journal_publications_verified=True,
            publication_observation=observation_method or 'live_baseline',
        )
    result['verification'].update(predecessor_slot=first['bank']['slot'],
                                  predecessor_blockhash=first['block']['hash'])
    if build is not None:
        require(parser_capture_build_inputs(config) == build_inputs, 'native-capture-build-input-changed')
    if attached:
        require(file_identity(auditor.resolve(strict=True))['sha256'] == build['rust_source_evidence_sha256'],
                'native-deployed-auditor-pin')
    owner_transport = attachment_transport or legacy_transport
    journal_transport = 'kafka' if attached else owner.get('journal', {}).get('transport', 'http-development')
    result['verification'].update(owner_journal_transport=journal_transport,
                                  owner_kafka_publications_verified=owner_transport is not None)
    if owner_transport is not None:
        result['verification'].update(owner_kafka_topic_sha256=owner_transport['topic_sha256'],
                                      owner_transport_approval_sha256=owner_transport['approval_sha256'])
    if attachment_transport is not None:
        result['verification']['owner_kafka_topic_id'] = attachment_transport['topic_id']
        result['verification']['deployed_owner_verified'] = True
        result['verification']['deployed_owner_socket_bound'] = attachment_transport['socket_bound']
    result['consecutive_predecessor'] = predecessor
    result['capture'] = capture
    return result


def capture_parser_only_archive(parser, auditor, source_file, witness_endpoint, directory, timeout, *,
                                expected_scope=None, expected_handoff=None,
                                candidate_build_manifest=None, candidate_build_manifest_sha256=None,
                                owner_transport_config=None, owner_transport_config_sha256=None):
    from r01_public_catalog_solana_process import free_port

    require(1 <= timeout <= 3600, 'native-capture-timeout-range')
    require(all(executable.is_file() and os.access(executable, os.X_OK) for executable in (parser, auditor)),
            'native-capture-binary')
    require((candidate_build_manifest is None) == (candidate_build_manifest_sha256 is None),
            'native-capture-build-manifest-pair')
    require((owner_transport_config is None) == (owner_transport_config_sha256 is None)
            and (owner_transport_config is None or candidate_build_manifest is not None),
            'native-capture-owner-transport-arguments')
    candidate = None
    owner_build = None
    if candidate_build_manifest is not None:
        candidate = read_build_manifest(candidate_build_manifest, candidate_build_manifest_sha256)
        parser = parser.resolve(strict=True)
        auditor = auditor.resolve(strict=True)
        owner_build = dict(manifest_sha256=candidate_build_manifest_sha256, source_commit=candidate['source']['commit'],
                           rust_parser_sha256=verify_build_artifact(candidate, 'rust-parser', parser),
                           rust_source_evidence_sha256=verify_build_artifact(candidate, 'rust-source-evidence', auditor))
    directory = directory.resolve()
    owner_transport = None
    capture_transport = {}
    owner_options = {}
    if owner_transport_config is not None:
        from parser_field_sampler import ParserTLS

        raw_plan = read_bounded_bytes(owner_transport_config, OWNER_TRANSPORT_MAX_BYTES,
                                     'native-capture-owner-transport', no_follow=True)
        require(is_hex(owner_transport_config_sha256) and digest(raw_plan) == owner_transport_config_sha256,
                'native-capture-owner-transport-pin')
        origin = owner_transport_config.parent.resolve(strict=True)
        transport = resolved_owner_transport(read_owner_transport(raw_plan), origin)
        capture_transport['tls_context'] = ParserTLS(**transport['client_tls']).context()
        owner_options['owner_transport'] = transport
        owner_transport = dict(version=1, approval_sha256=owner_transport_config_sha256,
                               approval_parent=str(origin), topic_sha256=digest(transport['approved_topic'].encode('ascii')))
    directory.mkdir(mode=0o700)
    config, archives, source, catalog = capture_owner_config(source_file, directory, free_port(),
                                                             publication_witness=witness_endpoint, **owner_options)
    if owner_transport is not None:
        fd = os.open(directory / 'owner-transport.json', os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with os.fdopen(fd, 'wb') as transport_file:
            transport_file.write(raw_plan)
    parser_capture_sources(source)
    if expected_handoff is not None:
        require(isinstance(source.get('catalog_discovery'), dict)
                and parser_scope_pool_ids([pool['id'] for pool in catalog['pools']]) == expected_handoff['before']
                and set(expected_handoff['before']) < set(expected_handoff['after']),
                'native-capture-handoff-discovery-configuration')
    if owner_build is not None:
        build_inputs = parser_capture_build_inputs(config)
        owner_build.update(build_inputs)
        verify_build_artifact(candidate, 'rust-parser', parser)
    chain = catalog['chain_key']
    started = time.monotonic()
    (predecessor, bank), observations, records = capture_parser_banks(
        parser, config, archives, directory / 'parser.log', timeout,
        expected_scope=expected_scope, expected_handoff=expected_handoff, **capture_transport)
    if owner_build is not None:
        verify_build_artifact(candidate, 'rust-parser', parser)
        require(parser_capture_build_inputs(config) == build_inputs, 'native-capture-build-input-changed')
    return finish_parser_capture(directory, auditor, witness_endpoint, config, source, chain,
                                 predecessor, bank, observations, records, started,
                                 expected_scope=expected_scope, expected_handoff=expected_handoff,
                                 owner_build=owner_build, owner_transport=owner_transport, candidate=candidate)


def finish_parser_capture(directory, auditor, witness_endpoint, config, source, chain,
                          predecessor, bank, observations, records, started, *,
                          expected_scope=None, expected_handoff=None, owner_build=None, owner_transport=None,
                          candidate=None, deployed_owner=None):
    sources = parser_capture_sources(source)
    capture = record_captured_bank(directory, bank, chain, None, 'owner-bank.json', sources)
    capture.update(version=3, mode='parser-only', witness_transaction_metadata=True,
                   source_fingerprint=digest(source['endpoint'].encode()),
                   publication_witness_sha256=digest(witness_endpoint.encode()),
                   published_banks=observations, duration_ms=round((time.monotonic() - started) * 1000))
    capture['predecessor'] = record_captured_bank(directory, predecessor, chain, None,
                                                 'owner-bank-predecessor.json', sources)
    if expected_handoff is not None:
        transition = observations[1]['owner_source'].pop('scope_transition')
        encoded_transition = json.dumps(transition, ensure_ascii=False, separators=(',', ':')).encode()
        require(len(encoded_transition) <= MAX_OWNER_REPORT_BYTES, 'native-capture-handoff-certificate-size')
        (directory / 'handoff-certificate.json').write_bytes(encoded_transition)
        data = json.dumps(records, ensure_ascii=False, separators=(',', ':')).encode()
        require(len(data) <= MAX_OWNER_REPORT_BYTES, 'native-capture-handoff-journal-size')
        (directory / 'handoff-journal.json').write_bytes(data)
        capture['scope_handoff'] = scope_handoff_pins(expected_handoff)
        capture['handoff_journal_sha256'] = digest(data)
        capture['handoff_certificate_sha256'] = digest(encoded_transition)
    elif records:
        require(len(observations) == 2
                and all(row.get('observation_method') == 'committed_native_bank_pair' for row in observations),
                'native-capture-publication-observation-method')
        data = json.dumps(records, ensure_ascii=False, separators=(',', ':')).encode()
        require(len(data) <= MAX_PUBLICATION_PAIR_BYTES, 'native-capture-bank-pair-journal-size')
        (directory / 'bank-pair-journal.json').write_bytes(data)
        capture['bank_pair_journal_sha256'] = digest(data)
    manifest_path = directory / 'capture.json'
    # Preserve the ordinary capture for retry if the audit or final binary check fails.
    write_capture_manifest(manifest_path, capture)
    if owner_build is not None:
        verify_build_artifact(candidate, 'rust-source-evidence', auditor)
        capture['owner_build'] = owner_build
    if owner_transport is not None:
        capture['owner_transport'] = owner_transport
    if deployed_owner is not None:
        capture['deployed_owner'] = deployed_owner
    result = verify_parser_capture(directory, auditor, witness_endpoint, config, capture, expected_scope=expected_scope,
                                   expected_handoff=expected_handoff)
    if owner_build is not None:
        verify_build_artifact(candidate, 'rust-source-evidence', auditor)
    capture['rpc_witness_response_sha256'] = parser_capture_witness_digests(result)
    write_capture_manifest(manifest_path, capture)
    write_native_capture_evidence(directory, result)
    return result['verification']


def write_capture_manifest(path, capture):
    manifest = (json.dumps(capture, indent=2) + '\n').encode()
    require(len(manifest) <= 64 << 10, 'native-capture-manifest-size')
    staging = path.with_suffix('.tmp')
    staging.write_bytes(manifest)
    staging.replace(path)


def write_native_capture_evidence(directory, result):
    staging = directory / 'evidence.tmp'
    staging.write_text(json.dumps(result, separators=(',', ':')) + '\n', encoding='utf-8')
    staging.replace(directory / 'evidence.json')


def capture_native_archive(parser, auditor, source_file, witness_endpoint, binary, router_config,
                           requests, directory, timeout, live_router=None, *, transaction_metadata=False):
    require(1 <= timeout <= 3600, 'native-capture-timeout-range')
    for executable in (parser, auditor, binary, live_router):
        if executable is not None:
            require(executable.is_file() and os.access(executable, os.X_OK), 'native-capture-binary')
    require(router_config.is_file(), 'native-capture-router-config')
    request_rows = archived_quote_requests(requests)
    native_imports()
    directory = directory.resolve()
    directory.mkdir(mode=0o700)
    from r01_public_catalog_solana_process import free_port
    config, archives, source, catalog = capture_owner_config(source_file, directory, free_port())
    require_independent_witness(source['endpoint'], witness_endpoint)
    chain = catalog['chain_key']
    require(all(row.get('chainKey') == chain for row in request_rows), 'native-capture-request-chain')
    request_file = directory / 'requests.json'
    request_file.write_text(json.dumps(request_rows, ensure_ascii=False, separators=(',', ':')), encoding='utf-8')
    started = time.monotonic()
    predecessor = None
    if live_router is None:
        bank = capture_sealed_archive(parser, config, archives, directory / 'parser.log', timeout)
    else:
        require({row.get('kind') for row in request_rows} == {'EXACT_IN', 'EXACT_OUT'},
                'native-capture-live-router-requires-both-quote-kinds')
        (predecessor, bank), observations = capture_with_live_router(
            parser, config, archives, live_router, directory, request_rows, timeout)
    transaction_metadata = (transaction_metadata or native_receipt_witness(bank.report) is not None
                            or (predecessor is not None and native_receipt_witness(predecessor.report) is not None))
    capture = record_captured_bank(directory, bank, chain, source['source_id'], 'owner-bank.json')
    capture.update(version=2, witness_transaction_metadata=transaction_metadata, live_router=live_router is not None,
                   source_fingerprint=digest(source['endpoint'].encode()),
                   request_sha256=canonical_json_digest(request_rows),
                   duration_ms=round((time.monotonic() - started) * 1000))
    if predecessor is not None:
        capture['predecessor'] = record_captured_bank(
            directory, predecessor, chain, source['source_id'], 'owner-bank-predecessor.json')
        live_payload = json.dumps({'request_sha256': capture['request_sha256'], 'banks': observations},
                                  separators=(',', ':')).encode('utf-8')
        require(len(live_payload) <= 16 << 20, 'native-capture-live-quotes-size')
        (directory / 'live-router-quotes.json').write_bytes(live_payload)
        capture['live_quotes_sha256'] = digest(live_payload)
    (directory / 'capture.json').write_text(json.dumps(capture, indent=2) + '\n', encoding='utf-8')

    def verify(captured, pin):
        coordinates = captured_bank_pin(pin)
        if auditor is not None:
            offline = audit_native_archive(auditor, config, captured.segment, *coordinates)
            verify_archive_account_boundary(offline, captured.report, {})
        verified = verify_native_report(captured.report, *coordinates, witness_endpoint,
                                        transaction_metadata=transaction_metadata)
        finish_captured_bank(verified, binary, router_config, request_file, capture, directory)
        return verified

    result = verify(bank, capture)
    if predecessor is not None:
        attach_consecutive_predecessor(result, verify(predecessor, capture['predecessor']))
    result['capture'] = capture
    write_native_capture_evidence(directory, result)
    return result['verification']


def replay_native_capture(directory, auditor, witness_endpoint, binary, router_config, output, *, offline_witness=False,
                          expected_scope=None, expected_handoff=None, expected_capture_sha256=None):
    directory = directory.resolve(strict=True)
    capture = read_bounded_json(directory / 'capture.json', 64 << 10, 'native-capture-pin',
                                expected_sha256=expected_capture_sha256, unique_keys=True)
    version = capture.get('version', 1)
    config = directory / 'config-test.yaml'
    if type(version) is int and version == 3:
        require(binary is None and router_config is None, 'native-capture-parser-only-router-arguments')
        result = verify_parser_capture(directory, auditor, witness_endpoint, config, capture, offline_witness=offline_witness,
                                       expected_scope=expected_scope, expected_handoff=expected_handoff)
        output.mkdir(mode=0o700)
        write_native_capture_evidence(output, result)
        return result['verification']
    require(type(version) is int and version in (1, 2) and 'owner_build' not in capture
            and (version == 1 or type(capture.get('live_router')) is bool),
            'native-capture-version')
    require(not offline_witness and witness_endpoint is not None and expected_scope is None and expected_handoff is None,
            'native-capture-parser-only-options')
    require(binary is not None and router_config is not None, 'native-capture-router-arguments')
    prior_capture = None
    if version == 2 and capture['live_router']:
        prior_capture = capture.get('predecessor')
        require(isinstance(prior_capture, dict) and isinstance(capture.get('live_quotes_sha256'), str)
                and len(capture['live_quotes_sha256']) == 64, 'native-capture-predecessor-pin')
    owner = read_bounded_json(config, 4 << 20, 'native-capture-owner-config')
    source = owner['yellowstone'][capture['chain']]['endpoint']
    require(digest(source.encode()) == capture['source_fingerprint'], 'native-capture-source-binding')
    require_independent_witness(source, witness_endpoint)
    requests = directory / 'requests.json'
    require(canonical_json_digest(archived_quote_requests(requests)) == capture['request_sha256'],
            'native-capture-request-binding')
    pin = captured_bank_pin(capture)
    if 'owner_report_sha256' in capture:
        report = read_captured_bank(directory, capture, 'owner-bank.json')
        result = verify_native_report(report, *pin, witness_endpoint, transaction_metadata=True)
    else:
        require(auditor is not None, 'native-capture-legacy-auditor-required')
        segment = (directory / capture['segment']).resolve(strict=True)
        require(segment.is_relative_to(directory), 'native-capture-segment-path')
        result = verify_native_archive(auditor, config, segment, *pin, witness_endpoint, transaction_metadata=True)
    finish_captured_bank(result, binary, router_config, requests, capture, directory)
    if prior_capture is not None:
        prior_report = read_captured_bank(directory, prior_capture, 'owner-bank-predecessor.json')
        prior_result = verify_native_report(prior_report, *captured_bank_pin(prior_capture), witness_endpoint,
                                            transaction_metadata=True)
        finish_captured_bank(prior_result, binary, router_config, requests, capture, directory)
        attach_consecutive_predecessor(result, prior_result)
    result['capture'] = capture
    output.mkdir(mode=0o700)
    (output / 'evidence.json').write_text(json.dumps(result, separators=(',', ':')) + '\n', encoding='utf-8')
    return result['verification']


def main():
    parser=argparse.ArgumentParser(description=__doc__);subs=parser.add_subparsers(dest='command',required=True)
    cap=subs.add_parser('capture');cap.add_argument('--protocol',required=True,choices=['raydium-cpmm','raydium-clmm','orca-whirlpools']);cap.add_argument('--pool',required=True);cap.add_argument('--output',type=Path,required=True);cap.add_argument('--endpoint',default='https://api.mainnet-beta.solana.com')
    run=subs.add_parser('run');run.add_argument('--sourcebank',type=Path,required=True);run.add_argument('--output',type=Path,required=True);run.add_argument('--amount',type=int,default=1000000)
    verify=subs.add_parser('verify');verify.add_argument('--sourcebank',type=Path,required=True);verify.add_argument('--evidence',type=Path,required=True)
    archive = subs.add_parser('verify-native-archive')
    for flag in ('auditor', 'config', 'segment'):
        archive.add_argument(f'--{flag}', type=Path)
    archive.add_argument('--owner-report', type=Path, help='JSON from the Parser historical native Bank endpoint')
    archive.add_argument('--output', type=Path, required=True)
    for flag in ('checksum', 'chain', 'blockhash', 'witness-endpoint'):
        archive.add_argument(f'--{flag}', required=True)
    archive.add_argument('--slot', type=int, required=True)
    archive.add_argument('--witness-transaction-metadata', action='store_true',
                         help='compare full transaction metadata, automatically enabled for native receipt witnesses')
    for flag in ('router-replay', 'router-config', 'quote-requests'):
        archive.add_argument(f'--{flag}', type=Path)
    archive.add_argument('--live-quotes', type=Path, help='previously captured live-router-quotes.json')
    archive.add_argument('--live-router-config', type=Path, help='configuration used to capture the live quotes')
    native = archive.add_mutually_exclusive_group()
    native.add_argument('--native-single-pool', action='store_true',
                        help='compare each single-swap estimate to original SBF with a slippage negative control')
    native.add_argument('--native-route', action='store_true',
                        help='compare each ordered allocation to original SBF in one local atomic transaction')
    window = subs.add_parser('capture-native-archive',
                             help='capture sealed native Banks and independently verify their finalized RPC evidence')
    for flag in ('parser', 'source', 'output'):
        window.add_argument(f'--{flag}', type=Path, required=True)
    for flag in ('router-replay', 'router-config', 'quote-requests'):
        window.add_argument(f'--{flag}', type=Path)
    window.add_argument('--auditor', type=Path, help='offline WAL auditor, required with --parser-only')
    window.add_argument('--candidate-build-manifest', type=Path, help='on-disk candidate build manifest for --parser-only')
    window.add_argument('--candidate-build-manifest-sha256', help='independently pinned SHA-256 of the manifest')
    window.add_argument('--owner-transport-config', type=Path, help='approved PostgreSQL/Kafka and mTLS capture profile')
    window.add_argument('--owner-transport-config-sha256', help='independently pinned SHA-256 of the capture profile')
    window.add_argument('--witness-endpoint', required=True)
    window.add_argument('--timeout', type=int, default=180, help='seconds to wait for sealed evidence')
    window_mode = window.add_mutually_exclusive_group()
    window_mode.add_argument('--live-router', type=Path, help='also verify normal Router quotes at two published banks')
    window_mode.add_argument('--parser-only', action='store_true',
                             help='verify two consecutive published Banks, both with native v5 receipt evidence')
    window.add_argument('--witness-transaction-metadata', action='store_true',
                        help='compare full transaction metadata, automatically enabled for native receipt witnesses')
    deployed = subs.add_parser('capture-deployed-native-archive',
                               help='observe an existing Linux Parser and copy two sealed Banks for offline audit')
    for flag in ('deployment-plan', 'candidate-build-manifest', 'parser-token-file', 'parser-tls-ca-file',
                 'parser-tls-cert-file', 'parser-tls-key-file', 'witness-endpoint-file', 'catalog', 'archives',
                 'auditor', 'output'):
        deployed.add_argument(f'--{flag}', required=True, type=Path)
    deployed.add_argument('--deployment-plan-sha256', required=True)
    deployed.add_argument('--candidate-build-manifest-sha256', required=True)
    deployed.add_argument('--owner-pid', required=True, type=int, help='Linux host PID of the existing Rust Parser')
    deployed.add_argument('--timeout', type=int, default=180)
    replay = subs.add_parser('replay-native-capture', help='reverify a retained parser-only or quote capture')
    for flag in ('capture-directory', 'output'):
        replay.add_argument(f'--{flag}', type=Path, required=True)
    for flag in ('router-replay', 'router-config'):
        replay.add_argument(f'--{flag}', type=Path, help='required for quote captures')
    replay.add_argument('--auditor', type=Path, help='offline WAL auditor for parser-only and legacy captures')
    replay.add_argument('--expected-capture-sha256', help='expected SHA-256 of replayed capture.json')
    replay_witness = replay.add_mutually_exclusive_group(required=True)
    replay_witness.add_argument('--witness-endpoint', help='fetch independent finalized RPC evidence again')
    replay_witness.add_argument('--offline-witness', action='store_true',
                                help='revalidate both recorded parser-only RPC witnesses and the sealed WAL without network access')
    for command in (window, deployed, replay):
        scope_options = command.add_mutually_exclusive_group(required=command is deployed)
        scope_options.add_argument('--expected-scope-pools', type=Path,
                                   help='independently approved JSON array of exact pool IDs for both parser-only Banks')
        scope_options.add_argument('--expected-scope-handoff', type=Path,
                                   help='independently approved JSON object with before and after exact pool ID lists')
    for command in (cap, run, verify):
        command.add_argument('--catalog', type=Path, default=CATALOG,
                             help='trusted catalog with the pinned deployment identity')
    args=parser.parse_args()
    expected_scope = getattr(args, 'expected_scope_pools', None)
    expected_handoff = getattr(args, 'expected_scope_handoff', None)
    if (expected_scope is not None or expected_handoff is not None) and args.command == 'capture-native-archive' and not args.parser_only:
        window.error('the expected scope options require --parser-only')
    if expected_scope is not None:
        expected_scope = parser_scope_pool_ids(read_bounded_json(expected_scope, 5 << 20, 'native-capture-expected-scope'))
    if expected_handoff is not None:
        expected_handoff = read_expected_scope_handoff(expected_handoff)
    if args.command == 'capture-deployed-native-archive':
        from parser_solana_deployed import capture_deployed

        result = capture_deployed(args, expected_scope, expected_handoff)
        print(json.dumps(result, indent=2))
        return
    if args.command == 'replay-native-capture':
        result = replay_native_capture(args.capture_directory, args.auditor, args.witness_endpoint,
                                       args.router_replay, args.router_config, args.output,
                                       offline_witness=args.offline_witness, expected_scope=expected_scope,
                                       expected_handoff=expected_handoff,
                                       expected_capture_sha256=args.expected_capture_sha256)
        print(json.dumps(result, indent=2))
        return
    if args.command == 'capture-native-archive':
        replay_args = (args.router_replay, args.router_config, args.quote_requests)
        build_pin = (args.candidate_build_manifest, args.candidate_build_manifest_sha256)
        if any(part is not None for part in build_pin) and (None in build_pin or not args.parser_only):
            window.error('the candidate build manifest and its SHA-256 must be supplied together with --parser-only')
        transport_pin = (args.owner_transport_config, args.owner_transport_config_sha256)
        if any(part is not None for part in transport_pin) and (None in transport_pin or None in build_pin or not args.parser_only):
            window.error('the owner transport profile and SHA-256 require a pinned parser-only candidate build')
        if args.parser_only:
            if args.auditor is None or any(replay_args):
                window.error('--parser-only requires --auditor and disallows Router arguments')
            result = capture_parser_only_archive(args.parser, args.auditor, args.source, args.witness_endpoint,
                                                 args.output, args.timeout, expected_scope=expected_scope,
                                                 expected_handoff=expected_handoff,
                                                 candidate_build_manifest=args.candidate_build_manifest,
                                                 candidate_build_manifest_sha256=args.candidate_build_manifest_sha256,
                                                 owner_transport_config=args.owner_transport_config,
                                                 owner_transport_config_sha256=args.owner_transport_config_sha256)
        else:
            if not all(replay_args):
                window.error('provide --router-replay, --router-config and --quote-requests or use --parser-only')
            result = capture_native_archive(args.parser, args.auditor, args.source, args.witness_endpoint,
                                            *replay_args, args.output, args.timeout, args.live_router,
                                            transaction_metadata=args.witness_transaction_metadata)
        print(json.dumps(result, indent=2))
        return
    if args.command == 'verify-native-archive':
        replay_args = (args.router_replay, args.router_config, args.quote_requests)
        if (any(replay_args) or args.native_single_pool or args.native_route) and not all(replay_args):
            archive.error('--router-replay, --router-config and --quote-requests must be supplied together')
        if (args.live_quotes or args.live_router_config) and not (
                args.live_quotes and args.live_router_config and all(replay_args)):
            archive.error('--live-quotes and --live-router-config require the router replay arguments')
        offline_args = (args.auditor, args.config, args.segment)
        if args.owner_report:
            if any(offline_args):
                archive.error('--owner-report cannot be combined with --auditor, --config or --segment')
            report = read_bounded_json(args.owner_report, 32 << 20, 'historical-bank-owner-report')
            result = verify_native_report(
                report, args.checksum, args.chain, args.slot, args.blockhash, args.witness_endpoint,
                transaction_metadata=args.witness_transaction_metadata)
        else:
            if not all(offline_args):
                archive.error('provide --owner-report or all of --auditor, --config and --segment')
            result = verify_native_archive(
                *offline_args, args.checksum, args.chain, args.slot, args.blockhash, args.witness_endpoint,
                transaction_metadata=args.witness_transaction_metadata)
        if args.live_quotes:
            attach_live_archived_comparison(result, args.router_replay, args.live_router_config,
                                            args.quote_requests, args.live_quotes)
        if all(replay_args):
            attach_quote_replays(result, *replay_args, native_route=args.native_route,
                                 native_single_pool=args.native_single_pool)
        args.output.write_text(json.dumps(result, indent=2) + '\n')
        print(json.dumps(result['verification'], indent=2))
        return
    if args.command=='verify':print(json.dumps(verify_saved_execution(json.loads(args.sourcebank.read_text()),json.loads(args.evidence.read_text()),catalog=args.catalog),indent=2));return
    if args.command=='capture':result=capture(args.protocol,args.pool,args.output,args.endpoint,catalog=args.catalog);print(json.dumps({'sourcebank':str(args.output/'sourcebank.json'),'binding':result['binding']},indent=2))
    else:
        result=run_native(json.loads(args.sourcebank.read_text()),args.amount,catalog=args.catalog);args.output.write_text(json.dumps(result,indent=2)+'\n');print(json.dumps({k:result[k] for k in ['bank_kind','controlled_net_recipient_verified','historical_original_bank_verified','original_token_cpi_observed']},indent=2))
        if not result['controlled_net_recipient_verified']:raise SystemExit(1)

if __name__=='__main__':main()

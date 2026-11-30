#!/usr/bin/env python3
"""Actual Raydium CLMM RPC decoder, synthetic finalized accounts, PG/Kafka replicas."""
from pathlib import Path
from http.server import BaseHTTPRequestHandler,ThreadingHTTPServer
import json,hashlib,copy,secrets,subprocess,tempfile,time,threading,base64
from infrastructure import ROOT,Infrastructure,port
from configuration import config_for,save_config,service_command,sample_for
from kafka_smoke import wait
from reorg_smoke import await_condition
from smoke import http,quote,wait_scope
OUT=ROOT/'integration/artifacts/local';BASE=json.loads((ROOT/'integration/test/solana/rayclmm-base.json').read_text());GOLDEN=json.loads((ROOT/'integration/test/contracts/rayclmm-quotes.json').read_text());ALPHABET='123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz'
PROGRAM=BASE['pool']['raydium_clmm']['program_id'];TOKEN=BASE['metadata']['token_program'];CLOCK=BASE['metadata']['clock']
def b58(b):
 n=int.from_bytes(b,'big');s=''
 while n:s=ALPHABET[n%58]+s;n//=58
 return '1'*(len(b)-len(b.lstrip(b'\0')))+s
def integer(b,at,n,size=8):b[at:at+size]=n.to_bytes(size,'little')
def keybytes(s):
 n=0
 for c in s:n=n*58+ALPHABET.index(c)
 return b'\0'*(len(s)-len(s.lstrip('1')))+n.to_bytes((n.bit_length()+7)//8,'big')
class Chain:
 def __init__(self):self.head=123456;self.timestamp=int(time.time());self.bad=None;self.reads=0;self.block_reads=0;self.fees_changed=False
 def pool(self):
  p=copy.deepcopy(BASE['pool'])
  if self.fees_changed:
   p['fee_numerator']=0
   for k in ['trade_fee_rate','protocol_fee_rate','fund_fee_rate']:p['raydium_clmm'][k]=0
  return p
 def accounts(self):
  p=self.pool();s=p['raydium_clmm'];out={};array_ids={a['address']for a in s['tick_arrays']}
  for address,a in BASE['rpc_accounts'].items():
   encoded=a['data'][0] if isinstance(a['data'],list)else a['data_base64'];d=bytearray(base64.b64decode(encoded))
   if address==CLOCK:integer(d,0,self.head+(1 if self.bad=='clock-slot'else 0));integer(d,32,self.timestamp)
   if address==s['programdata']:
    if self.bad=='program-code':d[-1]^=1
    if self.bad=='program-slot':integer(d,4,s['deployed_slot']+1)
   if address==TOKEN and self.bad=='token-code':d[-1]^=1
   if address==s['amm_config']and self.fees_changed:
    for offset in [43,47,53]:integer(d,offset,0,4)
   if address==p['pool_id']:
    if self.bad=='pool-pause':d[389]|=16
    if self.bad=='fee-on-output':d[390]=1
    if self.bad=='custom-seed':d[391]=1
    if self.bad=='dynamic-fee':d[1096]=1
    if self.bad=='not-open':integer(d,1080,self.timestamp)
    if self.bad=='reward':d[397+57]=1
   if address==s['vault0']and self.bad=='vault-authority':d[32:64]=keybytes(p['token0'])
   if address in array_ids:
    if self.bad=='limit-order':integer(d,44+124,1)
    if self.bad=='tick-net':
     for i in range(60):
      at=44+i*168
      if int.from_bytes(d[at+20:at+36],'little')>0:d[at+4:at+20]=((1<<127)-1).to_bytes(16,'little');break
   if address==s['observation']and self.bad=='observation-index':integer(d,17,100,2)
   out[address]={'owner':a['owner'],'data':[base64.b64encode(d).decode(),'base64'],'executable':a['executable'],'lamports':a['lamports'],'rentEpoch':0}
  if self.bad=='missing-array':out[s['tick_arrays'][0]['address']]=None
  return out
 def block(self,n):return {'blockhash':b58(hashlib.sha256(f'rayclmm/{n}'.encode()).digest()),'previousBlockhash':b58(hashlib.sha256(f'rayclmm/{n-1}'.encode()).digest()),'parentSlot':n-1,'blockTime':self.timestamp,'blockHeight':n}
 def provider(self):
  chain=self;required=set(BASE['rpc_request_accounts'])
  class Handler(BaseHTTPRequestHandler):
   def log_message(self,*args):pass
   def do_POST(self):
    q=json.loads(self.rfile.read(int(self.headers['Content-Length'])));method=q['method'];params=q['params'];result=None;error=None
    if method=='getGenesisHash':result='localnet'
    elif method=='getMultipleAccounts':
     assert set(params[0])==required and len(params[0])==len(required);assert params[1]['commitment']=='finalized'and params[1]['encoding']=='base64'and'minContextSlot'not in params[1];acc=chain.accounts();chain.reads+=1;result={'context':{'slot':chain.head},'value':[acc[k]for k in params[0]]}
    elif method=='getBlock':assert params[1]['commitment']=='finalized';result=chain.block(params[0]);chain.block_reads+=1
    else:error={'code':-32601,'message':method}
    body={'jsonrpc':'2.0','id':q['id']};body.update({'error':error}if error else{'result':result});raw=json.dumps(body).encode();self.send_response(200);self.send_header('Content-Type','application/json');self.send_header('Content-Length',str(len(raw)));self.end_headers();self.wfile.write(raw)
  server=ThreadingHTTPServer(('127.0.0.1',0),Handler);threading.Thread(target=server.serve_forever,daemon=True).start();return server

def expected(chain,amount,zero):return next(c['expected']['amount_out']for c in GOLDEN['cases']if c['pool']==chain.pool()and c['input']==amount and c['zero_for_one']==zero)

def load_exact_out_cases():
    return json.loads((ROOT / 'integration/test/contracts/rayclmm-exact-out.json').read_bytes())['cases']


def exact_out_inputs(cases, pool, target):
    source_pool = dict(pool, chain_key='solana:mainnet-beta')
    inputs = {}
    for case in cases:
        if case['passed'] and case['target'] == target and case['pool'] == source_pool:
            direction = case['zeroForOne']
            required = case['requiredInput']
            if inputs.setdefault(direction, required) != required:
                raise RuntimeError(f'conflicting CLMM native ExactOut inputs for {direction}')
    if inputs.keys() != {True, False}:
        raise RuntimeError('missing CLMM native ExactOut input for one or both directions')
    return inputs


def check_exact_out(router, token, chain, cases, target='15000'):
    pool = chain.pool()
    for zero_for_one, required in exact_out_inputs(cases, pool, target).items():
        request = {
            'chainKey': 'solana:localnet', 'kind': 'EXACT_OUT',
            'sellToken': pool['token0' if zero_for_one else 'token1'],
            'buyToken': pool['token1' if zero_for_one else 'token0'],
            'buyAmount': target, 'maxSellAmount': str(int(required) * 2),
            'slippageBps': 50, 'verification': 'FAST', 'constraints': {'maxHops': 1},
        }
        code, result = http(router + '/v1/quote-exact-out', token, request)
        if code != 200:
            raise RuntimeError(f'{router}: address-free CLMM ExactOut returned {code}: {result}')
        routes = result['routes']
        block = result['snapshotRef']['block']
        if (result.get('estimateOnly') is not True or result['requiredSellAmount'] != required
            or result['buyAmount'] != target or block['number_or_slot'] != chain.head
            or block['hash'] != chain.block(chain.head)['blockhash']
            or len(routes) != 1 or routes[0]['amounts'] != [required, target]
            or [edge['pool_id'] for edge in routes[0]['edges']] != [pool['pool_id']]):
            raise RuntimeError(f'{router}: CLMM ExactOut differs from native input {required}: {result}')


def run():
 exact_out_cases = load_exact_out_cases()
 report={'profile':'raydium-clmm-static-input-base-bitmap-normal-rpc-real-pg-kafka','production_ready':False,'checks':[]};chain=Chain();servers=[chain.provider(),chain.provider()];processes={};logs={}
 try:
  with Infrastructure() as infra,tempfile.TemporaryDirectory(prefix='xone-rayclmm-') as folder:
   chain.timestamp=int(time.time());root=Path(folder);token=secrets.token_urlsafe(32);names={'go':'chain-parser-go','rust':'chain-parser-rust','router1':'dex-router','router2':'dex-router'};ports={a:port() for a in names};configs={};sources=[f'http://127.0.0.1:{ports[a]}' for a in ['go','rust']]
   for a,name in names.items():
    c=config_for(name,root/a,token,ports[a]);c['journal'].update(transport='kafka',source_urls=sources,poll_interval_ms=100,request_timeout_ms=15000);c['journal']['kafka'].update(brokers=[infra.broker],topics={'evm:31337':'canonical.evm-31337.v1','solana:localnet':'canonical.solana-localnet.v1'},replica_id=a,transaction_timeout_ms=4000);c['control'].update(backend='disabled' if name=='dex-router' else 'postgres',dsn_file='' if name=='dex-router' else str(infra.dsnfile),instance_id=a,lease_ttl_ms=30000,renewal_ms=1000,min_commit_remaining_ms=7000);c['startup']['max_baseline_age_ms']=180000
    if a=='rust':c['chains'][0].update(genesis_hash='localnet',confirmation_tag='finalized',rpc_urls=[f'http://127.0.0.1:{s.server_port}' for s in servers],pools=[copy.deepcopy(BASE['pool_config'])])
    elif a=='go':sample_for('evm:31337',root/a/'fixtures',chain.timestamp*1000)
    else:c['routing'].update(max_state_age_ms=180000,quote_ttl_ms=60000)
    configs[a]=save_config(root/a/'config',c)
   def base(a):return f'http://127.0.0.1:{ports[a]}'
   def start(a):
    name=names[a];logs[a]=(OUT/f'rayclmm-{a}.log').open('ab');processes[a]=subprocess.Popen(service_command(name,configs[a],root/a/'fixtures' if a=='go' else None),cwd=ROOT/name,stdout=logs[a],stderr=subprocess.STDOUT)
   def stop(a):
    p=processes.pop(a,None)
    if p:
     p.terminate()
     try:p.wait(timeout=10)
     except subprocess.TimeoutExpired:p.kill();p.wait()
    if a in logs:logs.pop(a).close()
   def status(a):return http(base(a)+'/internal/chains/solana:localnet/status',token)
   def check(a,zero=True,amount='1000000'):
    p=chain.pool()
    request={'chainKey':'solana:localnet','kind':'EXACT_IN','sellToken':p['token0' if zero else 'token1'],
             'buyToken':p['token1' if zero else 'token0'],'sellAmount':amount,'slippageBps':50,'verification':'FAST'}
    code,result=http(base(a)+'/v1/quote',token,request)
    if code!=200:
     raise RuntimeError(f'{a}: address-free CLMM quote returned {code}: {result}')
    expected_out=expected(chain,amount,zero)
    if result['grossBuyAmount']!=expected_out:
     raise RuntimeError(f'{a}: expected CLMM output {expected_out}, got {result["grossBuyAmount"]}')
    if (result['consumedIn']!=amount or result['refund']!='0' or result.get('estimateOnly') is not True
        or result['verification']['level']!='INDICATIVE'):
     raise RuntimeError(f'{a}: invalid CLMM quote accounting: {result}')
    return result
   def current(a):return status(a)[1].get('snapshot_ref',{}).get('block',{}).get('number_or_slot')==chain.head
   try:
    for a in ['go','rust']:start(a);wait(base(a)+'/health/ready')
    for a in ['router1','router2']:start(a);wait(base(a)+'/health/live');wait_scope(base(a),token,'solana:localnet')
    for a in ['router1','router2']:
     for amount in ['1000000','2000000000']:check(a,True,amount);check(a,False,amount)
     check_exact_out(base(a), token, chain, exact_out_cases)
    report['checks'].append('normal-rust-rpc-finalized-program-clock-base-bitmap-and-both-direction-cross-tick-amounts')
    snap=http(base('rust')+'/internal/chains/solana:localnet/baseline',token)[1];p=snap['pools'][0];s=p['raydium_clmm'];assert len(s['bitmap'])==16 and len(s['observations'])==100 and len(s['tick_arrays'])==7 and s['bank_slot']==chain.head and not p.get('orca_whirlpool') and not p.get('v3')
    report['checks'].append('independent-q64-base-bitmap-sixty-tick-arrays-and-observation-cross-protobuf')
    previous_amounts={a:check(a)['grossBuyAmount']for a in ['router1','router2']}
    chain.fees_changed=True;chain.head+=1
    for a in ['router1','router2']:
     await_condition(lambda:current(a),'new CLMM bank not published')
     updated=check(a);assert updated['grossBuyAmount']!=previous_amounts[a],'stale CLMM quote after config fee change'
     check(a,False);check(a,True,'2000000000');check(a,False,'2000000000')
     check_exact_out(base(a), token, chain, exact_out_cases)
     snap=http(base('rust')+'/internal/chains/solana:localnet/baseline',token)[1];decoded=snap['pools'][0]
     assert decoded['fee_numerator']==0 and all(decoded['raydium_clmm'][k]==0 for k in ['trade_fee_rate','protocol_fee_rate','fund_fee_rate'])
    report['checks'].append('sequential-finalized-config-fee-change-updates-both-replica-state-and-native-matched-amounts')
    for fault in ['program-code','program-slot','token-code','clock-slot','pool-pause','fee-on-output','custom-seed','dynamic-fee','not-open','reward','vault-authority','limit-order','tick-net','missing-array','observation-index']:
     old={a:check(a)['snapshotRef']['online_generation'] for a in ['router1','router2']};chain.bad=fault;chain.head+=1
     for a in old:await_condition(lambda:status(a)[0]==503,f'{a}: invalid CLMM dependency {fault} not revoked');quote(base(a),token,'evm:31337','B')
     chain.bad=None
     for a,generation in old.items():
      await_condition(lambda:status(a)[1].get('snapshot_ref',{}).get('online_generation',0)>generation,
                      f'{a}: CLMM scope did not recover after {fault}')
      check(a)
     report['checks'].append('unsupported-'+fault+'-revokes-solana-only-and-qualified-baseline-restores')
    stop('router1');start('router1');wait(base('router1')+'/health/live');wait_scope(base('router1'),token,'solana:localnet');check('router1');check('router1',False);assert chain.fees_changed;report['checks'].append('memory-only-router-restores-typed-clmm-state-from-owner-checkpoint-tail')
    check_exact_out(base('router1'), token, chain, exact_out_cases)
    report['checks'].append('address-free-bidirectional-exact-out-matches-native-before-and-after-fee-change-and-router-restart')
    report['address_free_bidirectional_exact_in'] = True
    report['address_free_bidirectional_exact_out'] = True
    report['passed']=True;report['atomic_account_batches']=chain.reads;report['finalized_block_reads']=chain.block_reads
   finally:
    for a in list(processes):stop(a)
 finally:
  for s in servers:s.shutdown();s.server_close()
 report.update(measured_at_unix_ms=int(time.time()*1000),tool_sha256=hashlib.sha256(Path(__file__).read_bytes()).hexdigest());return report
if __name__=='__main__':
 OUT.mkdir(parents=True,exist_ok=True)
 try:r=run()
 except Exception as e:(OUT/'rayclmm-three-service-smoke.json').write_text(json.dumps({'passed':False,'production_ready':False,'error':str(e),'error_type':type(e).__name__},indent=2)+'\n');raise
 (OUT/'rayclmm-three-service-smoke.json').write_text(json.dumps(r,indent=2)+'\n');print(json.dumps(r,indent=2))

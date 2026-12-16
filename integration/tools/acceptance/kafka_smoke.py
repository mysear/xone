#!/usr/bin/env python3
"""Real local PG/Kafka, two parser owners, two complete router replicas and empty-disk takeover."""
from configuration import config_for,save_config,sample_for,service_command
from infrastructure import Infrastructure,ROOT,port
from smoke import http,wait_scope,quote as smoke_quote,oracle,cached_quote,reclaimed_quote
from pathlib import Path
import argparse,hashlib,json,secrets,subprocess,tempfile,time,signal,urllib.request
OUT=ROOT/'integration/artifacts/local'
CHAINS={'evm:31337':'C','solana:localnet':'B'}
TOPICS={'evm:31337':'canonical.evm-31337.v1','solana:localnet':'canonical.solana-localnet.v1'}
def wait(url,token=None,timeout=40):
 end=time.monotonic()+timeout
 while time.monotonic()<end:
  try:
   if http(url,token)[0]==200:return
  except (OSError,ValueError):pass
  time.sleep(.1)
 raise RuntimeError('Readiness timeout: '+url)
def digest(path):
 sha=hashlib.sha256()
 with path.open('rb') as stream:
  for chunk in iter(lambda:stream.read(1024*1024),b''):sha.update(chunk)
 return sha.hexdigest()
def run(out=OUT,binaries=None,*,takeover_load=False):
 if not __debug__:raise RuntimeError('Acceptance requires Python assertions')
 report={'profile':'real-local-pg-kafka-multi-replica','production_ready':False,'checks':[],'samples':[],'binaries':{}}
 report['fixture_pool_counts']={}
 if takeover_load:
  from kafka_takeover_load import exercise,fixture,prepare_fixture,request_for
  fixture_clock=int(time.time())*1000
 def quote(url,token,chain,buy):
  if not takeover_load:return smoke_quote(url,token,chain,buy)
  body=request_for(chain,buy,'EXACT_IN',-1)
  status,result=http(url+'/v1/quote',token,body)
  assert status==200,(chain,status,result.get('error'))
  return body,result
 for chain in CHAINS:
  template=json.loads((ROOT/'integration/test'/chain.split(':')[0]/'baseline.json').read_text())
  pools=fixture(chain)[0] if takeover_load else template['pools']
  assert template['reference']['block']['chain_key']==chain and pools
  assert all(p['chain_key']==chain for p in pools) and len({p['pool_id'] for p in pools})==len(pools)
  report['fixture_pool_counts'][chain]=len(pools)
 with Infrastructure(topics=TOPICS.values()) as infra,tempfile.TemporaryDirectory(prefix='xone-kafka-smoke-') as folder:
  root=Path(folder);token=secrets.token_urlsafe(32);ports={n:port() for n in ['go1','go2','rust1','rust2','router1','router2']};configs={};processes={};names={'go1':'chain-parser-go','go2':'chain-parser-go','rust1':'chain-parser-rust','rust2':'chain-parser-rust','router1':'dex-router','router2':'dex-router'};source_urls=[f'http://127.0.0.1:{ports[n]}' for n in ['go1','go2','rust1','rust2']]
  assert len(set(ports.values()))==len(ports),'Duplicate service ports'
  for alias,name in names.items():
   directory=root/alias;config=config_for(name,directory,token,ports[alias])
   if name!='dex-router':
    for chain in config['chains']:
     sample_for(chain['key'],directory/'fixtures',fixture_clock if takeover_load else int(time.time()*1000))
     if takeover_load:prepare_fixture(chain['key'],directory/'fixtures')
   config['journal'].update(transport='kafka',source_urls=source_urls,poll_interval_ms=100,request_timeout_ms=2000)
   config['journal']['kafka'].update(brokers=[infra.broker],topics=TOPICS,replica_id=alias,transaction_timeout_ms=2000)
   config['control'].update(backend='disabled' if name=='dex-router' else 'postgres',dsn_file='' if name=='dex-router' else str(infra.dsnfile),instance_id=alias,lease_ttl_ms=8000,renewal_ms=500,min_commit_remaining_ms=3000)
   config['startup']['max_baseline_age_ms']=120000
   if name=='dex-router':config['routing'].update(max_state_age_ms=120000,quote_ttl_ms=60000)
   if takeover_load and name=='dex-router':config['logging']['trace_sample_every']=1
   configs[alias]=save_config(directory/'config',config)
  def start(alias):
   name=names[alias]
   command=service_command(name,configs[alias],root/alias/'fixtures' if name!='dex-router' else None)
   binary=Path((binaries or {}).get(name) or command[0]).resolve(strict=True)
   command[0]=str(binary)
   if name not in report['binaries']:report['binaries'][name]={'path':str(binary),'sha256':digest(binary)}
   with (out/f'kafka-{alias}.log').open('ab') as log:
    processes[alias]=subprocess.Popen(command,cwd=ROOT/name,stdout=log,stderr=subprocess.STDOUT)

  def stop(alias,kill=False):
   p=processes.pop(alias,None)
   if p:
    p.send_signal(signal.SIGCONT)
    p.kill() if kill else p.terminate()
    try:p.wait(timeout=10)
    except subprocess.TimeoutExpired:p.kill();p.wait()
  def base(alias):return f'http://127.0.0.1:{ports[alias]}'
  def current(alias,chain):return http(base(alias)+'/internal/chains/'+chain+'/status',token)
  def interrupt(alias,target,old,trigger):
   if not takeover_load:
    before=time.monotonic()
    trigger()
    return before
   peer,=CHAINS.keys()-{target}
   baseline={s['alias']:s['status'][peer] for s in report['samples'][-2:]}
   proc=processes[alias]
   assert proc.poll() is None
   window=exercise(target,peer,CHAINS[peer],old,baseline,processes,base,token,current,trigger)
   if alias=='rust1':assert proc.returncode==-signal.SIGKILL
   window.update(owner_pid=proc.pid,signal='SIGSTOP' if alias=='go1' else 'SIGKILL')
   report.setdefault('takeover_load',[]).append(window)
   return window['trigger_ns']/1e9
  def await_generation(alias,chain,old,buy='C'):
   deadline=time.monotonic()+30
   while time.monotonic()<deadline:
    status,state=current(alias,chain)
    if status==200 and state['snapshot_ref']['online_generation']>old:return quote(base(alias),token,chain,buy)[1]
    time.sleep(.1)
   raise RuntimeError('Generation takeover timed out: '+alias+'/'+chain)
  def sample(phase,alias,expected=None):
   process=processes[alias]
   assert process.poll() is None,(phase,alias,process.returncode)
   results={};scopes={}
   for chain,buy in CHAINS.items():
    request,result=quote(base(alias),token,chain,buy)
    ref=result['snapshotRef']
    assert ref['block']['chain_key']==result['chainKey']==chain and ref['online_generation']==result['onlineGeneration']>=1
    assert result['consumedIn']==request['sellAmount'] and result['refund']=='0' and int(result['grossBuyAmount'])>0
    status,state=current(alias,chain)
    assert status==200 and state['ready'] is True and state['chain_key']==chain,(phase,alias,chain,status,state)
    assert state['readiness_scope']=='LOCAL_QUOTE_SCOPE' and state['snapshot_ref']==ref
    assert state['quote_view_id']==result['quoteViewId'] and result['quoteViewId']
    assert state['graph_version']==result['graphVersion']
    assert state['scope_pool_count']==report['fixture_pool_counts'][chain],(phase,alias,chain,state['scope_pool_count'])
    scopes[chain]={key:state[key] for key in ('ready','readiness_scope','snapshot_ref','quote_view_id','graph_version','scope_pool_count')}
    results[chain]=result
   assert process.poll() is None,(phase,alias,process.returncode)
   # Graph versions are local counters and can reset on a fresh process.
   values={chain:{key:q[key] for key in ('snapshotRef','quoteViewId','consumedIn','refund','grossBuyAmount','minBuyAmount')} for chain,q in results.items()}
   if expected is not None:assert values==expected,(phase,alias,values,expected)
   quotes={chain:dict(value,graphVersion=results[chain]['graphVersion']) for chain,value in values.items()}
   report['samples'].append({'phase':phase,'alias':alias,'pid':process.pid,'time_unix_ms':int(time.time()*1000),'quotes':quotes,'status':scopes})
   return results,values
  def both(phase,expected=None):
   results,values=sample(phase,'router1',expected)
   sample(phase,'router2',values)
   return results,values
  def restarted_ready():
   process=processes['router1']
   assert process.poll() is None,('router1 exited during restart',process.returncode)
   try:
    if http(base('router1')+'/health/live')[0]!=200:return False
    for chain in CHAINS:
     status,state=current('router1',chain)
     if status!=200 or not state.get('ready'):return False
    return True
   except OSError:return False
  try:
   for alias in ['go1','rust1']:start(alias);wait(base(alias)+'/health/ready')
   start('go2');wait(base('go2')+'/health/live');assert http(base('go2')+'/health/ready')[0]==503;assert http(base('go2')+'/health/startup')[0]==200;start('rust2');wait(base('rust2')+'/health/live');assert http(base('rust2')+'/health/startup')[0]==200;assert http(base('rust2')+'/health/ready')[0]==503;report['checks'].append('both-standby-types-complete-startup-without-advertising-state-ready')
   for alias in ['router1','router2']:start(alias);wait(base(alias)+'/health/live');wait_scope(base(alias),token,'evm:31337');wait_scope(base(alias),token,'solana:localnet')
   initial,original=both('initial')
   first=initial['evm:31337']
   snapshot=http(base('go1')+'/internal/chains/evm:31337/baseline',token)[1];oracle(snapshot,first);request=urllib.request.Request(base('go1')+'/internal/chains/evm:31337/bootstrap',headers={'Authorization':'Bearer '+token});
   with urllib.request.urlopen(request,timeout=3) as response:
    assert response.headers['content-type']=='application/x-protobuf';raw=response.read()
   decoded=subprocess.run(['protoc','--proto_path='+str(ROOT/'common/protoc/proto'),'--decode=dex.v1.OwnerBootstrap',str(ROOT/'common/protoc/proto/dex/v1/state.proto')],input=raw,capture_output=True,check=True).stdout.decode();assert 'uint256_be:' in decoded and 'canonical.evm-31337.v1' in decoded;report['checks'].append('live-protobuf-bootstrap-and-binary-uint256-amounts');report['checks'].append('two-independent-complete-router-replicas-from-transactional-owner-cursors')
   sol=initial['solana:localnet'];assert sol['onlineGeneration']>=1;report['checks'].append('go-and-rust-producers-publish-shared-transactional-wire-contract')
   prior=cached_quote(base('router1'),token,first)
   router_log=out/'kafka-router1.log';offset=router_log.stat().st_size
   before=interrupt('go1','evm:31337',first['snapshotRef'],lambda:processes['go1'].send_signal(signal.SIGSTOP))
   takeover=await_generation('router1','evm:31337',first['onlineGeneration']);other=await_generation('router2','evm:31337',first['onlineGeneration']);assert takeover['snapshotRef']['canonical_epoch']==first['snapshotRef']['canonical_epoch'];assert takeover['snapshotRef']['writer_epoch']>first['snapshotRef']['writer_epoch'];assert takeover['grossBuyAmount']==other['grossBuyAmount'];report['paused_owner_empty_disk_takeover_ms']=round((time.monotonic()-before)*1000);report['checks'].append('paused-owner-empty-private-kv-standby-takeover-without-reorg')
   report['quote_revocation']=reclaimed_quote(base('router1'),token,prior,takeover,router_log,offset)
   processes['go1'].send_signal(signal.SIGCONT);wait(base('go1')+'/health/live');assert http(base('go1')+'/health/ready')[0]==503;report['checks'].append('paused-old-owner-cannot-resurrect-expired-lease-or-become-ready');stop('go1',True);start('go1');wait(base('go1')+'/health/live');assert http(base('go1')+'/health/ready')[0]==503;report['checks'].append('old-owner-restart-remains-standby-and-old-quotes-invalidated')
   _,stable=both('evm-takeover')
   if takeover_load:assert stable['evm:31337']['snapshotRef']==report['takeover_load'][-1]['promoted']
   assert stable['evm:31337']['snapshotRef']==takeover['snapshotRef']==other['snapshotRef']
   assert stable['solana:localnet']==original['solana:localnet']
   stop('router1')
   sample('router1-offline','router2',stable)
   fresh=root/'router1-rebuilt'
   config=json.loads(configs['router1'].read_text())
   config['state']['path']=str(fresh/'state')
   configs['router1']=save_config(fresh/'config',config)
   assert not (fresh/'state').exists()
   start('router1')
   deadline=time.monotonic()+40
   ready=restarted_ready()
   while not ready:
    before_ms=int(time.time()*1000)
    sample('router1-starting','router2',stable)
    ready=restarted_ready()
    report['samples'][-1]['router1']={'pid':processes['router1'].pid,'ready_before':False,'ready_after':ready,'before_unix_ms':before_ms,'after_unix_ms':int(time.time()*1000)}
    if ready:break
    if time.monotonic()>=deadline:raise RuntimeError('Empty Router did not recover both chains')
    time.sleep(.1)
    ready=restarted_ready()
   assert any(s['phase']=='router1-starting' and not s['router1']['ready_after'] for s in report['samples']),'No complete dual-chain sample within restart window'
   rebuilt,_=both('router1-recovered',stable)
   assert rebuilt['evm:31337']['onlineGeneration']==takeover['onlineGeneration']
   report['checks'].extend(['memory-only-router-recovers-current-checkpoint-and-bounded-kafka-tail','healthy-peer-quotes-both-chains-during-router-outage-and-restart'])
   interrupt('rust1','solana:localnet',sol['snapshotRef'],lambda:stop('rust1',True))
   wait(base('rust2')+'/health/ready')
   for alias in ('router1','router2'):
    new_sol=await_generation(alias,'solana:localnet',sol['onlineGeneration'],'B')
    assert new_sol['snapshotRef']['canonical_epoch']==sol['snapshotRef']['canonical_epoch']
    assert new_sol['snapshotRef']['writer_epoch']>sol['snapshotRef']['writer_epoch']
    if takeover_load:assert new_sol['snapshotRef']==report['takeover_load'][-1]['promoted']
   _,final=both('solana-takeover')
   assert final['evm:31337']==stable['evm:31337'] and final['solana:localnet']['snapshotRef']==new_sol['snapshotRef']
   report['checks'].append('rust-empty-disk-postgres-kafka-floor-recovery-and-other-chain-isolation')
   for binary in report['binaries'].values():assert digest(Path(binary['path']))==binary['sha256'],'Binary changed during acceptance'
   report['passed']=True
  finally:
   for alias in list(processes):stop(alias)
 if takeover_load:
  report['router_log_sha256']={alias:digest(out/f'kafka-{alias}.log') for alias in ('router1','router2')}
  report['checks'].append('both-router-replicas-quote-unaffected-chain-through-each-owner-takeover')
 report['measured_at_unix_ms']=int(time.time()*1000);report['tool_sha256']=digest(Path(__file__));(out/'kafka-three-service-smoke.json').write_text(json.dumps(report,indent=2)+'\n');print(json.dumps(report,indent=2))
if __name__=='__main__':
 parser=argparse.ArgumentParser(description=__doc__)
 parser.add_argument('--out',type=Path,help='New directory for logs and report')
 parser.add_argument('--go-parser',type=Path)
 parser.add_argument('--rust-parser',type=Path)
 parser.add_argument('--router',type=Path)
 parser.add_argument('--takeover-load',action='store_true',help='Quote the unaffected chain during each owner takeover')
 args=parser.parse_args()
 out=args.out or OUT
 out.mkdir(mode=0o700,parents=True,exist_ok=args.out is None)
 try:run(out,{'chain-parser-go':args.go_parser,'chain-parser-rust':args.rust_parser,'dex-router':args.router},takeover_load=args.takeover_load)
 except Exception as e:
  (out/'kafka-three-service-smoke.json').write_text(json.dumps({'passed':False,'production_ready':False,'error':str(e),'error_type':type(e).__name__},indent=2)+'\n');raise

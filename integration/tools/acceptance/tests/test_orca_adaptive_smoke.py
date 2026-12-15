import sys,unittest,base64,copy
from pathlib import Path
sys.path.insert(0,str(Path(__file__).resolve().parents[1]))
import orca_adaptive_smoke as m
import orca_adaptive_dynamic_smoke as dynamic
import orca_adaptive_rewards_smoke as rewards
class AdaptiveSmoke(unittest.TestCase):
 def test_quote_uses_fixture_wallets_and_native_trade_direction(self):
  wallets=m.fixture_quote_request('solana:localnet')
  for left in (True,False):
   item={'pool':{'token0':'mint0','token1':'mint1'},'trade':{'params':{'amount':'25','a_to_b':left}}}
   request=m.adaptive_quote_request(item)
   self.assertEqual(request,dict(wallets,sellToken='mint0' if left else 'mint1',buyToken='mint1' if left else 'mint0',sellAmount='25'))
 def test_original_banks_are_replayed_with_one_finalized_slot(self):
  c=m.Chain()
  for phase in range(5):
   if phase:c.advance(phase)
   ids=set().union(*[c.required(i)for i in c.items]);v=c.rpc('getMultipleAccounts',[sorted(ids),{'commitment':'finalized','encoding':'base64'}]);self.assertEqual(v['context']['slot'],c.head);self.assertEqual(len(ids),len(v['value']));clock=base64.b64decode(c.accounts[m.CLOCK]['data'][0]);self.assertEqual(int.from_bytes(clock[:8],'little'),c.head);self.assertEqual(int.from_bytes(clock[32:40],'little'),c.timestamp);self.assertEqual({i['pool']['orca_whirlpool']['bank_slot']for i in c.items},{c.head});self.assertEqual(c.block(c.head)['blockTime'],c.timestamp)
 def test_follow_reads_only_complete_finalized_banks_at_or_above_the_floor(self):
  options={'commitment':'finalized','encoding':'base64'}
  for module in (m,dynamic,rewards):
   with self.subTest(source=module.__name__):
    c=module.Chain()
    ids=sorted(set().union(*(c.required(i) for i in c.items)))
    expected=c.rpc('getMultipleAccounts',[ids,options])
    for floor in (0,c.head-1,c.head):
     self.assertEqual(c.rpc('getMultipleAccounts',[ids,dict(options,minContextSlot=floor)]),expected)
    for floor in (c.head+1,-1,False,True,None,0.0,'0'):
     with self.assertRaises(ValueError):c.rpc('getMultipleAccounts',[ids,dict(options,minContextSlot=floor)])
    for keys in (ids[:-1],ids+ids[:1],ids+['foreign']):
     with self.assertRaises(ValueError):c.rpc('getMultipleAccounts',[keys,options])
    for invalid in (dict(options,commitment='confirmed'),dict(options,encoding='base58')):
     with self.assertRaises(ValueError):c.rpc('getMultipleAccounts',[ids,invalid])
 def test_quote_head_and_ancestor_probes_retain_each_slot_clock(self):
  for module in (m,dynamic,rewards):
   with self.subTest(source=module.__name__):
    c=module.Chain()
    first=c.head
    header=c.rpc('getBlock',[first,{'commitment':'finalized'}])
    self.assertEqual(header['blockTime'],c.timestamp)
    c.advance(1)
    self.assertEqual(c.block(c.head)['previousBlockhash'],header['blockhash'])
    c.advance(2)
    self.assertEqual(c.rpc('getSlot',[{'commitment':'confirmed'}]),c.head)
    self.assertEqual(c.rpc('getBlock',[c.head,{'commitment':'confirmed'}])['blockTime'],c.timestamp)
    for commitment in ('finalized','confirmed'):
     self.assertEqual(c.rpc('getBlock',[first,{'commitment':commitment}]),header)
     for slot in (first-1,c.head+1,float(first)):
      with self.assertRaises(ValueError):c.rpc('getBlock',[slot,{'commitment':commitment}])
    with self.assertRaises(ValueError):c.rpc('getBlock',[first,{'commitment':'processed'}])
    with self.assertRaises(ValueError):c.rpc('getSlot',[{'commitment':'processed'}])
 def test_faults_modify_actual_source_dependencies(self):
  for module in (m,dynamic,rewards):
   c=module.Chain()
   for fault in module.FAULTS:
    with self.subTest(source=module.__name__,fault=fault):
     if module is m:c.advance(3,fault)
     else:c.advance_recovery(fault)
     p=c.items[0]['pool']
     s=p['orca_whirlpool']
     targets={'program-code':s['programdata'],'token-code':'TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA','clock-slot':module.CLOCK}
     for key in ('oracle-owner','oracle-binding','oracle-length','trade-gate','future-reference'):targets[key]=s['oracle']
     for key in ('tier-seed','reward','reward-control','reward-vault','uninitialized-reward-growth'):targets[key]=p['pool_id']
     for key in ('dynamic-array','dynamic-bitmap','dynamic-truncated','dynamic-trailing','array-discriminator'):targets[key]=s['tick_arrays'][0]['address']
     ids=sorted(set().union(*(c.required(i) for i in c.items)))
     original=copy.deepcopy(c.accounts)
     self.assertNotEqual(c.last_fault_read,(c.head,fault))
     response=c.rpc('getMultipleAccounts',[ids,{'commitment':'finalized','encoding':'base64','minContextSlot':c.head}])
     self.assertEqual(response['context']['slot'],c.head)
     self.assertEqual(c.last_fault_read,(c.head,fault))
     self.assertEqual(c.accounts,original)
     actual=dict(zip(ids,response['value'],strict=True))
     self.assertEqual([key for key in ids if original[key]!=actual[key]],[targets[fault]])
     if fault=='oracle-binding':
      raw=base64.b64decode(actual[s['oracle']]['data'][0])
      self.assertEqual(module.b58(raw[8:40]),p['token0'])
 def test_live_wire_encoder_is_available_in_all_variants(self):
  for module in (m,dynamic,rewards):
   c=module.Chain()
   self.assertEqual(module.wire.encode({'pools':[c.items[0]['pool']]}),m.wire.encode({'pools':[c.items[0]['pool']]}))
 def test_reference_replays_selected_competing_pool_routes_with_carried_state(self):
  c=m.Chain();items=c.items;pid=items[0]['pool']['pool_id'];p=items[0]['pool'];requests=[]
  class Native:
   def request(self,req):
    requests.append(copy.deepcopy(req))
    return {'status':'fulfilled','amount_in':req['params']['amount'],'amount_out':str(int(req['params']['amount'])*2),'amount_remaining':'0','post_accounts':{'next':len(requests)},'next_state':{}}
  req={'sellToken':p['token0'],'buyToken':p['token1'],'sellAmount':'30'};edge={'pool_id':pid,'protocol':m.clean_config(items[0]['original_config'])['protocol'],'zero_for_one':True}
  routes=[{'amount_in':str(n),'amount_out':str(n*2),'path':{'edges':[edge],'amount_out':str(n*2)}}for n in [10,20]];quote={'routes':routes,'consumedIn':'30','grossBuyAmount':'60','refund':'0'}
  self.assertEqual(m.replay_plan(quote,req,items,Native()),2);self.assertEqual(requests[1]['bank']['accounts'],{'next':1});quote['grossBuyAmount']='61'
  with self.assertRaises(ValueError):m.replay_plan(quote,req,items,Native())
if __name__=='__main__':unittest.main()

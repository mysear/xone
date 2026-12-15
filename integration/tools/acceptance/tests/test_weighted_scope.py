import copy
import unittest
from unittest.mock import patch
from weighted_smoke import validate_quote

class WeightedHeadersTest(unittest.TestCase):
 def test_anchor_metadata_survives_fork_fault_recovery_and_large_gap(self):
  import weighted_smoke,weighted_static_smoke
  for module in (weighted_smoke,weighted_static_smoke):
   with self.subTest(module=module.__name__),patch('weighted_smoke.time.time',return_value=1000) as clock:
    chain=module.Chain()
    self.assertEqual(chain.block(0)['parentHash'],'0x'+'00'*32)
    self.assertEqual(chain.block(1)['parentHash'],module.GENESIS)
    parent=chain.block(chain.head)
    clock.return_value=1010
    chain.advance()
    original=chain.block(chain.head)
    chain.fork_at=chain.head;chain.branch=1
    fork=chain.block(chain.head)
    self.assertNotEqual(original['hash'],fork['hash'])
    self.assertEqual(fork['parentHash'],parent['hash'])
    self.assertEqual(chain.block(chain.head-1),parent)
    for count in (1,200):
     anchor=chain.head
     before=chain.block(anchor)
     clock.return_value+=count
     chain.advance('manager',count=count)
     self.assertEqual(chain.head,anchor+count)
     self.assertEqual(chain.bad,'manager')
     failed=chain.block(chain.head)
     chain.bad=None
     self.assertEqual(chain.block(chain.head),failed)
     self.assertEqual(chain.block(anchor),before)
     self.assertEqual(chain.block(anchor+1)['parentHash'],before['hash'])
     self.assertEqual(failed['parentHash'],chain.block(chain.head-1)['hash'])
     self.assertEqual(failed['timestamp'],hex(clock.return_value))

class WeightedScope(unittest.TestCase):
 def quote(self):return {'grossBuyAmount':'99','consumedIn':'100','refund':'0','verification':{'level':'INDICATIVE'},'snapshotRef':{'block':{'hash':'bank','number_or_slot':100},'online_generation':2},'onlineGeneration':2,'quality':{'candidateScope':['a','b','c']}}
 def check(self,v,status=200):return validate_quote(status,v,{},'100','99',self.quote()['snapshotRef'],{'a','b','c'})
 def test_exact_scope_and_bank_pass(self):self.check(self.quote())
 def test_partial_scope_fails(self):
  q=self.quote();q['quality']['candidateScope'].pop()
  with self.assertRaises(ValueError):self.check(q)
 def test_duplicate_scope_fails(self):
  q=self.quote();q['quality']['candidateScope'][-1]='a'
  with self.assertRaises(ValueError):self.check(q)
 def test_old_complete_bank_fails(self):
  q=self.quote();q['snapshotRef']['block']['hash']='other'
  with self.assertRaises(ValueError):self.check(q)
 def test_outer_generation_and_amount_and_verification_fail(self):
  for key,value in [('onlineGeneration',1),('grossBuyAmount','98'),('refund','1')]:
   q=self.quote();q[key]=value
   with self.assertRaises(ValueError):self.check(q)
  q=self.quote();q['verification']['level']='VERIFIED'
  with self.assertRaises(ValueError):self.check(q)
 def test_optimized_fail_closed(self):
  import weighted_smoke as module
  ns={'__file__':module.__file__,'__name__':'optimized_weighted_smoke'}
  from pathlib import Path
  exec(compile(Path(module.__file__).read_text(),module.__file__,'exec',optimize=2),ns)
  with self.assertRaises(ValueError):ns['validate_quote'](503,{}, {},'100','99',{},set())

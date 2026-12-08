from contextlib import ExitStack
import hashlib
import json
from pathlib import Path
import tempfile
import threading
import unittest
from unittest.mock import patch
from urllib.error import HTTPError
from urllib.request import Request, urlopen

from current_v2_evidence import provider_id
from r02_public_factory_process import proxy
from slipstream_history_window import READ_ONLY_METHODS, audit_state, history_job


class SlipstreamHistoryWindowTests(unittest.TestCase):
    def test_rpc_proxy_denies_a_batch_with_an_out_of_window_method(self):
        requests = [dict(jsonrpc='2.0', id=1, method='eth_chainId', params=[]),
                    dict(jsonrpc='2.0', id=2, method='eth_sendRawTransaction', params=['0x'])]
        denied = threading.Event()
        with ExitStack() as stack, patch('r02_public_factory_process.subprocess.run') as upstream:
            address = proxy(stack, 'https://example.invalid', lambda: 1,
                            allowed_methods=READ_ONLY_METHODS, offline_miss=denied)
            with self.assertRaises(HTTPError) as error:
                urlopen(Request(address, data=json.dumps(requests).encode()), timeout=2)
            self.assertEqual(error.exception.code, 403)
            self.assertTrue(denied.is_set())
            upstream.assert_not_called()

    def test_offline_witness_cannot_fall_back_to_http(self):
        endpoints = ['https://one.example', 'https://two.example']
        block = {'number_or_slot': 67575372}
        snapshot = {'reference': {'block': block}, 'pools': []}
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory)
            evidence = dict(block=block, sources=[dict(source_id=provider_id(url), records=None) for url in endpoints])
            data = json.dumps(evidence).encode()
            (path / 'pool-state.json').write_bytes(data)
            with patch('slipstream_history_window.read_endpoint') as read:
                with self.assertRaisesRegex(ValueError, 'SLIPSTREAM_HISTORY_RETAINED_WITNESSES'):
                    audit_state(endpoints, snapshot, path, path / 'pool-state.json', hashlib.sha256(data).hexdigest())
                read.assert_not_called()

    def test_fixed_history_job_requires_the_exact_older_block_and_owner_epoch(self):
        old = {'number_or_slot': 48157126, 'hash': 'old'}
        initial = {'block': {'number_or_slot': 67575370, 'hash': 'current'}, 'canonical_epoch': 2}
        job = dict(Reason='ACCEPTANCE_FIXED_HISTORY_GAP', From=48157126, To=48157126,
                   Next=48157127, Done=True, LastHash='old', Baseline=initial['block'], CanonicalEpoch=2)
        status = dict(history=dict(Queue=dict(Jobs=[job], AcceptanceFixedHeight=48157126, Complete=False)))
        self.assertEqual(history_job(status, old, initial), job)
        job['CanonicalEpoch'] = 1
        with self.assertRaisesRegex(ValueError, 'SLIPSTREAM_HISTORY_FIXED_JOB'):
            history_job(status, old, initial)

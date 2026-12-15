"""Check grouped factory reads and supplement publication independently of RPC availability."""
from copy import deepcopy
from hashlib import sha256
from http.client import IncompleteRead
from io import BytesIO
import json
import os
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch
from urllib.error import HTTPError, URLError

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import grid_factory_proofs as factory


ETH_RESPONSES = (Path(__file__).resolve().parents[3] / 'test/source/deployment-catalog/evidence'
                 / 'ethereum-uniswap-v2-factory-26511767')


def parser_fields():
    rows = [dict(archive_id=name, missing=[]) for name in ('base-aerodrome-v2', 'optimism-velodrome-v2')]
    missing = ['MISSING_FACTORY_PAIR_FORWARD_PROOF', 'MISSING_FACTORY_PAIR_REVERSE_PROOF']
    for index, name in enumerate(('ethereum-uniswap-v2', 'ethereum-uniswap-v2-dai-weth', 'bsc-pancake-v2')):
        address = '0x' + ('ab' if index < 2 else 'cd') * 20
        block = '0x' + ('ef' if index < 2 else 'ff') * 32
        keys = ['0x' + str(index * 2 + direction) * 64 for direction in (1, 2)]
        anchor = dict(blockHash=block, requireCanonical=True)
        rows.append(dict(archive_id=name, block_hash=block, factory=address,
                         pool='0x' + str(index + 1) * 40, missing=missing.copy(),
                         factory_request=dict(method='eth_getProof', params=[address, keys, anchor])))
    return dict(rows=rows)


def response(group):
    request = group['request']
    address, keys, _ = request['params']
    entries = [dict(key=key, value='0x' + key[2:42], proof=['0xab']) for key in keys]
    proof = dict(address=address, accountProof=['0xab'], storageProof=entries[::-1],
                 codeHash='0x' + 'a' * 64, storageHash='0x' + 'b' * 64, nonce='0x1', balance='0x0')
    return dict(jsonrpc='2.0', id=request['id'], result=proof)


class FactoryProofTests(unittest.TestCase):
    def test_single_slot_and_number_preserve_the_original_anchor(self):
        eth, bsc = factory.requests_for(parser_fields())
        for group, height in ((eth, 26511767), (bsc, 136159243)):
            original = deepcopy(group)
            address, keys, anchor = original['request']['params']
            for by_number in (False, True):
                for single in (False, True):
                    requests = factory.transport_requests(group, single, by_number)
                    self.assertEqual(len({req['id'] for req in requests}), len(requests))
                    self.assertEqual([req['params'] for req in requests],
                                     [[address, part, hex(height) if by_number else anchor]
                                      for part in ([[key] for key in keys] if single else [keys])])
                    self.assertEqual(group, original)

    def test_single_slot_rejects_mixed_or_incomplete_files_before_network(self):
        with TemporaryDirectory() as tmp, patch.object(factory, 'generate_fields', return_value=parser_fields()), \
                patch.dict(os.environ, GRID_TEST_ENDPOINT='https://archive.example'), \
                patch.object(factory, 'request') as rpc:
            root = Path(tmp)
            inputs = root / 'inputs'
            inputs.mkdir()
            (inputs / '211.json').write_bytes(b'{}')
            args = ['--responses', str(inputs), '--by-number', 'evm:56', '--single-slot', 'evm:56', '--partial']
            with self.assertRaisesRegex(ValueError, 'incomplete factory response group'):
                factory.main(['--from-archives', str(root / 'missing'), *args])
            with self.assertRaisesRegex(ValueError, 'duplicate factory response source'):
                factory.main(['--from-archives', str(root / 'mixed'), *args, '--rpc', 'evm:56', 'GRID_TEST_ENDPOINT'])
            (inputs / '212.json').write_bytes(b'{}')
            (inputs / '2.json').write_bytes(b'{}')
            with self.assertRaisesRegex(ValueError, 'unexpected factory response file'):
                factory.main(['--from-archives', str(root / 'extra'), *args])
            rpc.assert_not_called()

    def test_single_slot_rejects_changed_account_source_key_or_id(self):
        _, bsc = factory.requests_for(parser_fields())
        first, second = factory.transport_requests(bsc, True, True)
        url = 'https://archive.example/private'
        for change in ('accountProof', 'storageHash', 'id', 'key', 'endpoint', 'error'):
            a, b = response(dict(request=first)), response(dict(request=second))
            if change in ('accountProof', 'storageHash'):
                b['result'][change] = ['0xcd'] if change == 'accountProof' else '0x' + 'c' * 64
            elif change == 'id':
                b['id'] = a['id']
            elif change == 'key':
                b['result']['storageProof'] = a['result']['storageProof']
            elif change == 'error':
                del b['result']
                b['error'] = dict(code=-32005, message=url)
            replies = [(200, factory.encode(a), url), (200, factory.encode(b), url + '/2' if change == 'endpoint' else url)]
            with self.subTest(change=change), TemporaryDirectory() as tmp, \
                    patch.object(factory, 'generate_fields', return_value=parser_fields()), \
                    patch.dict(os.environ, GRID_TEST_ENDPOINT=url), patch.object(factory, 'request', side_effect=replies):
                out = Path(tmp) / 'result'
                with self.assertRaises(ValueError) as error:
                    factory.main(['--from-archives', str(out), '--by-number', 'evm:56', '--single-slot', 'evm:56',
                                  '--rpc', 'evm:56', 'GRID_TEST_ENDPOINT', '--partial'])
                self.assertNotIn(url, str(error.exception))
                if change == 'error':
                    self.assertEqual(str(error.exception), 'evm:56: factory RPC error code -32005')
                else:
                    self.assertIn('evm:56: factory wire id 212', str(error.exception))
                self.assertFalse((out / 'supplement.json').exists())
                self.assertFalse((out / 'responses/212.json').exists())

    def test_transport_diagnostics_identify_second_slot_without_exposing_provider(self):
        url = 'https://archive.example/private'
        _, bsc = factory.requests_for(parser_fields())
        first, _ = factory.transport_requests(bsc, True, True)
        ok = 200, factory.encode(response(dict(request=first))), url
        failures = [
            (HTTPError(url, 403, url, {}, BytesIO(url.encode())), 'HTTP 403'),
            (HTTPError(url, 429, url, {}, BytesIO(url.encode())), 'HTTP 429'),
            ((503, url.encode(), url), 'HTTP 503'),
            ((url, url.encode(), url), 'invalid HTTP status'),
            (TimeoutError(url), 'timeout'),
            (URLError(TimeoutError(url)), 'timeout'),
            (URLError(url), 'connection failed'),
            (ConnectionResetError(url), 'connection failed'),
            (IncompleteRead(url.encode()), 'connection failed'),
            (ValueError(url), 'request validation failed'),
            ((200, url.encode(), url), 'invalid factory response JSON'),
        ]
        for failure, label in failures:
            with self.subTest(label=label), TemporaryDirectory() as tmp, \
                    patch.object(factory, 'generate_fields', return_value=parser_fields()), \
                    patch.dict(os.environ, GRID_TEST_ENDPOINT=url), \
                    patch.object(factory, 'request', side_effect=[ok, failure]):
                out = Path(tmp) / 'result'
                with self.assertRaises(ValueError) as error:
                    factory.main(['--from-archives', str(out), '--by-number', 'evm:56', '--single-slot', 'evm:56',
                                  '--rpc', 'evm:56', 'GRID_TEST_ENDPOINT', '--partial'])
                self.assertEqual(str(error.exception), f'evm:56: factory wire id 212: {label}')
                self.assertEqual((out / 'responses/211.json').read_bytes(), ok[1])
                self.assertFalse((out / 'responses/212.json').exists())
                self.assertFalse((out / 'supplement.json').exists())

    def test_group_by_chain_factory_and_anchor_then_split_by_key(self):
        fields = parser_fields()
        eth, bsc = factory.requests_for(fields)
        self.assertEqual([eth['chain_key'], bsc['chain_key']], ['evm:1', 'evm:56'])
        for group, expected in ((eth, fields['rows'][2:4]), (bsc, fields['rows'][4:])):
            self.assertEqual(group['archive_ids'], [row['archive_id'] for row in expected])
            request = group['request']
            self.assertEqual(request['method'], 'eth_getProof')
            self.assertEqual(request['params'][1], [key for row in expected
                                                    for key in row['factory_request']['params'][1]])
            self.assertEqual(request['params'][2], dict(blockHash=expected[0]['block_hash'], requireCanonical=True))
            reply = response(group)
            parts = factory.split_response(group, reply)
            self.assertEqual(len(parts), len(expected))
            for part, row in zip(parts, expected, strict=True):
                self.assertEqual(part['archive_id'], row['archive_id'])
                self.assertEqual(part['block_hash'], row['block_hash'])
                self.assertEqual(part['proof']['accountProof'], reply['result']['accountProof'])
                self.assertCountEqual([entry['key'] for entry in part['proof']['storageProof']],
                                      row['factory_request']['params'][1])

    def test_inconsistent_or_unpinned_requests_are_rejected(self):
        for mutation in ('noncanonical', 'different_block', 'different_factory', 'duplicate_slot', 'duplicate_pool'):
            fields = parser_fields()
            target = fields['rows'][2]
            params = target['factory_request']['params']
            if mutation == 'noncanonical':
                params[2]['requireCanonical'] = False
            elif mutation == 'different_block':
                params[2]['blockHash'] = '0x' + '1' * 64
            elif mutation == 'different_factory':
                params[0] = '0x' + '1' * 40
            elif mutation == 'duplicate_slot':
                params[1][1] = params[1][0]
            else:
                fields['rows'].append(deepcopy(target))
            with self.subTest(mutation=mutation), self.assertRaises(ValueError):
                factory.requests_for(fields)

    def test_ambiguous_or_incomplete_rpc_result_is_not_split(self):
        group = factory.requests_for(parser_fields())[0]
        for mutation in ('id', 'bool_id', 'error', 'factory', 'missing', 'duplicate', 'extra'):
            reply = response(group)
            entries = reply['result']['storageProof']
            if mutation == 'id':
                reply['id'] += 1
            elif mutation == 'bool_id':
                reply['id'] = True
            elif mutation == 'error':
                reply['error'] = dict(code=-32000, message='missing trie node')
            elif mutation == 'factory':
                reply['result']['address'] = '0x' + 'a' * 40
            elif mutation == 'missing':
                entries.pop()
            elif mutation == 'duplicate':
                entries[-1] = entries[0]
            else:
                entries.append(dict(entries[0], key='0x' + '9' * 64))
            with self.subTest(mutation=mutation), self.assertRaises(ValueError):
                factory.split_response(group, reply)

    def test_mixed_source_error_never_publishes_or_exposes_rpc_details(self):
        url = 'https://archive.example/private'
        with TemporaryDirectory() as tmp, patch.dict(os.environ, GRID_TEST_ENDPOINT=url), \
                patch.object(factory, 'generate_fields', return_value=parser_fields()), \
                patch.object(factory, 'request') as request:
            root = Path(tmp)
            eth, bsc = factory.requests_for(parser_fields())
            (root / '1.json').write_text(json.dumps(response(eth)))
            error = dict(jsonrpc='2.0', id=bsc['request']['id'],
                         error=dict(code=-32005, message=f'rate limit for {url}', data='operator detail'))
            request.return_value = 200, json.dumps(error).encode(), url
            with self.assertRaises(ValueError) as raised:
                factory.main(['--from-archives', str(root / 'failed'), '--responses', str(root),
                              '--rpc', 'evm:56', 'GRID_TEST_ENDPOINT', '--partial'])
            self.assertEqual(str(raised.exception), 'evm:56: factory RPC error code -32005')
            request.assert_called_once()
            self.assertFalse((root / 'failed/supplement.json').exists())
            self.assertFalse((root / 'failed/responses/2.json').exists())

    def test_offline_import_only_publishes_after_reverification(self):
        # The actual account and storage trie verification has its own fixture in grid_parser_fields.cjs.
        def generate(reports, output, supplement=None):
            fields = parser_fields()
            if supplement is not None:
                raw = Path(supplement).read_bytes()
                supplied = {r['archive_id']: r['proof'] for r in json.loads(raw)['rows']}
                for row in fields['rows']:
                    if row['archive_id'] in supplied:
                        row.update(missing=[], factory_proof=supplied[row['archive_id']],
                                   supplement_sha256=sha256(raw).hexdigest())
            output.write_text(json.dumps(fields))
            return fields

        with TemporaryDirectory() as tmp, patch.object(factory, 'generate_fields', side_effect=generate):
            root = Path(tmp)
            inputs = root / 'responses'
            inputs.mkdir()
            self.assertEqual(factory.main([str(root), str(root / 'plan')]), 0)
            groups = json.loads((root / 'plan/requests.json').read_text())['groups']
            self.assertFalse((root / 'plan/supplement.json').exists())
            args = ['--responses', str(inputs)]
            for i, group in enumerate(groups, 1):
                (inputs / f'{i}.json').write_text(json.dumps(response(group)))
                if i == 1:
                    self.assertEqual(factory.main([str(root), str(root / 'strict'), *args]), 1)
                    self.assertEqual(factory.main([str(root), str(root / 'partial'), *args, '--partial']), 0)
                    partial = json.loads((root / 'partial/summary.json').read_text())
                    self.assertFalse(partial['complete'])
                    self.assertEqual(partial['missing'], groups[1]['archive_ids'])
            self.assertEqual(factory.main([str(root), str(root / 'full'), *args]), 0)
            self.assertTrue(json.loads((root / 'full/summary.json').read_text())['complete'])
            self.assertEqual(len(json.loads((root / 'full/supplement.json').read_text())['rows']), 3)
            # The two sources must be disjoint even when their responses would agree.
            url = 'https://archive.example'
            hybrid = [*args, '--rpc', 'evm:56', 'GRID_TEST_ENDPOINT']
            with patch.dict(os.environ, GRID_TEST_ENDPOINT=url), patch.object(factory, 'request') as request:
                request.return_value = 200, (inputs / '2.json').read_bytes(), url
                with self.assertRaisesRegex(ValueError, 'duplicate factory response source'):
                    factory.main(['--from-archives', str(root / 'overlap'), *hybrid])
                request.assert_not_called()
                self.assertFalse((root / 'overlap/supplement.json').exists())
                (inputs / '2.json').unlink()
                self.assertEqual(factory.main(['--from-archives', str(root / 'mixed'), *hybrid]), 0)
                request.assert_called_once()
                self.assertEqual(json.loads(request.call_args.args[1]), groups[1]['request'])
                self.assertEqual((root / 'mixed/supplement.json').read_bytes(),
                                 (root / 'full/supplement.json').read_bytes())
            # Only the explicitly configured chain may be queried.
            rpc_args = ['--rpc', 'evm:1', 'GRID_TEST_ENDPOINT', '--partial']
            with patch.dict(os.environ, GRID_TEST_ENDPOINT=url), patch.object(factory, 'request') as request:
                request.return_value = 200, json.dumps(response(groups[0])).encode(), url
                self.assertEqual(factory.main([str(root), str(root / 'rpc'), *rpc_args]), 0)
                request.assert_called_once()
                self.assertEqual(request.call_args.args[0], url)
                self.assertEqual(json.loads(request.call_args.args[1]), groups[0]['request'])
                self.assertEqual((root / 'rpc/supplement.json').read_bytes(),
                                 (root / 'partial/supplement.json').read_bytes())
                request.return_value = 503, b'', url
                with self.assertRaises(ValueError):
                    factory.main([str(root), str(root / 'failed'), *rpc_args])
                self.assertFalse((root / 'failed/supplement.json').exists())
            with patch.object(factory, 'generate_fields', side_effect=[parser_fields(), ValueError('bad trie')]):
                with self.assertRaisesRegex(ValueError, 'bad trie'):
                    factory.main([str(root), str(root / 'bad'), *args])
                self.assertFalse((root / 'bad/supplement.json').exists())


class ArchiveProofTests(unittest.TestCase):
    def test_numbered_single_slot_archive_round_trip_and_invalid_witness(self):
        proof = json.loads((ETH_RESPONSES / '1.json').read_text())['result']
        slots = {row['key']: row for row in proof['storageProof']}
        url = 'https://archive.example/private'
        replies = {}

        def send(endpoint, body, _budget):
            req = json.loads(body)
            self.assertEqual(endpoint, url)
            address, keys, height = req['params']
            key, = keys
            self.assertEqual((address, height), (proof['address'].lower(), hex(26511767)))
            raw = factory.encode(dict(jsonrpc='2.0', id=req['id'], result=dict(proof, storageProof=[slots[key]])))
            replies[req['id']] = req, raw
            return 200, raw, endpoint

        with TemporaryDirectory() as tmp, patch.dict(os.environ, GRID_TEST_ENDPOINT=url):
            root = Path(tmp)
            args = ['--single-slot', 'evm:1', '--by-number', 'evm:1', '--partial']
            with patch.object(factory, 'request', side_effect=send):
                self.assertEqual(factory.main(['--from-archives', str(root / 'capture'), *args,
                                               '--rpc', 'evm:1', 'GRID_TEST_ENDPOINT']), 0)
            plan = json.loads((root / 'capture/requests.json').read_text())['groups'][0]
            self.assertEqual(plan['wire_requests'], [req for req, _ in replies.values()])
            self.assertEqual(list(replies), [111, 112, 113, 114])
            inputs = root / 'capture/responses'
            for key, (_, raw) in replies.items():
                self.assertEqual((inputs / f'{key}.json').read_bytes(), raw)
            with patch.object(factory, 'request') as rpc:
                offline = [*args, '--responses', str(inputs)]
                self.assertEqual(factory.main(['--from-archives', str(root / 'offline'), *offline]), 0)
                self.assertEqual((root / 'capture/supplement.json').read_bytes(),
                                 (root / 'offline/supplement.json').read_bytes())
                path = inputs / '114.json'
                bad = json.loads(path.read_bytes())
                bad['result']['storageProof'][0]['proof'].pop()
                path.write_bytes(factory.encode(bad))
                with self.assertRaises(subprocess.CalledProcessError):
                    factory.main(['--from-archives', str(root / 'bad'), *offline])
                self.assertFalse((root / 'bad/supplement.json').exists())
                rpc.assert_not_called()

    def test_archive_mode_rejects_report_arguments(self):
        with TemporaryDirectory() as tmp:
            out = Path(tmp) / 'result'
            run = subprocess.run([sys.executable, '-B', factory.__file__, '--from-archives', tmp, str(out)],
                                 capture_output=True, timeout=30)
            self.assertEqual(run.returncode, 2)
            self.assertFalse(out.exists())

    def test_fixed_factory_requests_and_archived_ethereum_proofs(self):
        raw = (ETH_RESPONSES / '1.json').read_bytes()
        self.assertEqual(sha256(raw).hexdigest(), 'e772116c4d93a548fb7e71aa49576f932ec13234c8ed8c8978e4886b4262209a')
        with TemporaryDirectory() as tmp, patch.object(factory, 'original_reports') as reports, \
                patch.object(factory, 'request') as rpc:
            out = Path(tmp) / 'result'
            self.assertEqual(factory.main(['--from-archives', str(out), '--responses', str(ETH_RESPONSES),
                                           '--partial']), 0)
            reports.assert_not_called()
            rpc.assert_not_called()
            self.assertFalse((out / 'parser-fields.json').exists())
            fields = json.loads((out / 'archive-fields.json').read_text())['rows']
            self.assertTrue(all('report_sha256' not in row for row in fields))
            eth, bsc = json.loads((out / 'requests.json').read_text())['groups']
            self.assertEqual(eth['archive_ids'], ['ethereum-uniswap-v2', 'ethereum-uniswap-v2-dai-weth'])
            self.assertEqual(eth['chain_key'], 'evm:1')
            self.assertEqual(bsc['chain_key'], 'evm:56')
            self.assertEqual(bsc['archive_ids'], ['bsc-pancake-v2'])
            self.assertEqual(bsc['request'], dict(jsonrpc='2.0', id=2, method='eth_getProof', params=[
                '0xca143ce32fe78f1f7019d7d551a6402fc5350c73',
                ['0x846c8efbc0b12133b36a4326303e3f99fb18fef66cf562aff5e67de54d708f98',
                 '0x10707c47aa32dfb658fc6ee3183ac6bd99bba1446662e983e5d7eb6c0ba8905d'],
                dict(blockHash='0x8ee6acf27f4c134bd8418a8058cf5f0afd738627652ac702dc00549151e72834',
                     requireCanonical=True)]))
            self.assertEqual(json.loads((out / 'summary.json').read_text()),
                             dict(complete=False, missing=bsc['archive_ids'], verified=eth['archive_ids']))
            self.assertEqual((out / 'responses/1.json').read_bytes(), raw)
            rows = json.loads((out / 'supplement.json').read_text())['rows']
            self.assertEqual([r['archive_id'] for r in rows], eth['archive_ids'])
            result = json.loads(raw)['result']
            for i, row in enumerate(rows):
                self.assertEqual(row['block_hash'], '0x48ab82e7129eccd5b626d74dbdb9d60f5e3825272f7f89b1afa89b2c8df8abef')
                self.assertEqual(row['proof'], dict(result, storageProof=result['storageProof'][2*i:2*i+2]))

    def test_storage_witness_mutation_does_not_publish_even_partial_proof(self):
        reply = json.loads((ETH_RESPONSES / '1.json').read_text())
        # Keep the correct address, storage key and mapped pool. Corrupt only the last trie node.
        nodes = reply['result']['storageProof'][-1]['proof']
        nodes[-1] = nodes[-1][:-1] + ('1' if nodes[-1][-1] == '0' else '0')
        with TemporaryDirectory() as tmp:
            out = Path(tmp) / 'result'
            (Path(tmp) / '1.json').write_text(json.dumps(reply))
            run = subprocess.run([sys.executable, '-B', factory.__file__, '--from-archives', str(out),
                                  '--responses', tmp, '--partial'], capture_output=True, timeout=300)
            self.assertEqual(run.returncode, 1)
            self.assertIn(b'Factory proof collection failed', run.stderr)
            self.assertTrue((out / 'requests.json').exists())
            self.assertFalse((out / 'supplement.json').exists())


if __name__ == '__main__':
    unittest.main()

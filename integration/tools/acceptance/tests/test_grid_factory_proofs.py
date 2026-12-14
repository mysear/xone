"""Check grouped factory reads and supplement publication independently of RPC availability."""
from copy import deepcopy
from hashlib import sha256
import json
import os
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import grid_factory_proofs as factory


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
            # Only the explicitly configured chain may be queried.
            url = 'https://archive.example'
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


if __name__ == '__main__':
    unittest.main()

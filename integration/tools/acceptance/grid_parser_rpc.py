"""Replay only block-bound observations produced by grid_parser_fields.cjs."""
import re

from r01_public_catalog import ROOT, load_json, require, rpc
from r01_public_catalog_evm_normal import StageFixedRPC


class GridRPC(StageFixedRPC):
    def __init__(self, source, calls, refs, directory, validated_storage, original, evidence):
        super().__init__(source, calls, refs, directory, validated_storage)
        pool, = original['parser_baseline']['body']['pools']
        require(evidence['missing'] == [] and evidence['archive_id'] == original['id']
                and evidence['pool'] == pool['pool_id']
                and evidence['block_hash'] == original['fixed_H']['hash'] == self.header['hash']
                and evidence['state_root'] == self.header['stateRoot'],
                'GRID_RPC_INCOMPLETE_OR_WRONG_BLOCK')
        self.extra = {}
        self.proofs = {}
        self.lock = None
        pair = pool['pool_id']
        tokens = [pool['token0'], pool['token1']]
        selector = '0x70a08231' + pair[2:].zfill(64)
        # A balance returned for a zero sender is not a pair-context observation.
        sender = {} if pool['protocol'] == 'uniswap-v2' else {'from': pair}
        for i, token in enumerate(tokens):
            require(token == evidence[f'token{i}'], 'GRID_RPC_TOKEN_IDENTITY')
            self._record(evidence, token, selector, int(evidence[f'raw_balance{i}']), sender)
        if pool['protocol'] == 'uniswap-v2':
            factory = pool['v2']['factory']
            require(factory == evidence['factory'], 'GRID_RPC_FACTORY_IDENTITY')
            for first, second in [tokens, tokens[::-1]]:
                data = '0xe6a43905' + first[2:].zfill(64) + second[2:].zfill(64)
                self._record(evidence, factory, data, int(pair, 16), {})
            for data, key in [('0x5909c0d5', 'price0_cumulative_last'),
                              ('0x5a3d5493', 'price1_cumulative_last')]:
                self._record(evidence, pair, data, int(evidence['swap'][key]), {})
            value = evidence['lock_storage'][pair + ':' + f'0x{12:064x}']
            require(value == f'0x{1:064x}', 'GRID_RPC_PAIR_LOCK')
            self.lock = (pair, value)
        elif pool['protocol'] == 'pancake-v2':
            self._bsc_receipts(source)
            proofs = evidence['proofs']
            self.proofs = {proof['address'].lower(): proof for proof in proofs}
            require(len(proofs) == 4 and set(self.proofs) == {pair, pool['v2']['factory'], *tokens},
                    'GRID_RPC_ACCOUNT_COVERAGE')

    def _bsc_receipts(self, source):
        # This archive binds the bulk response through receipt-input, not
        # through the canonical-native-receipts path used by FixedRPC.
        binding = load_json(source / 'receipt-input.json')
        require(binding['chain_key'] == 'evm:56' and binding['full_block'] == self.anchor['header'],
                'GRID_RPC_BSC_RECEIPT_SOURCE')
        rows = rpc(ROOT, binding['receipts'], 'eth_getBlockReceipts', [self.header['hash']])
        txs = self.header['transactions']
        require(isinstance(rows, list) and len(rows) == len(txs), 'GRID_RPC_BSC_RECEIPT_COUNT')
        receipts = {}
        for i, (tx, row) in enumerate(zip(txs, rows)):
            label = tx['hash']
            require(label not in receipts and row['transactionHash'] == label
                    and row['transactionIndex'] == hex(i) and row['blockHash'] == self.header['hash']
                    and row['blockNumber'] == self.header['number'], 'GRID_RPC_BSC_RECEIPT_POSITION')
            receipts[label] = row
        require(not self.extra_receipts.keys() & receipts.keys()
                and (not self.receipts or self.receipts == receipts), 'GRID_RPC_BSC_RECEIPT_CONFLICT')
        self.receipts = receipts

    def _record(self, evidence, to, data, value, sender):
        matches = [r for r in evidence['traces'] if r['to'] == to and r['data'] == data]
        require(len(matches) == 1, 'GRID_RPC_GETTER_COVERAGE')
        trace = matches[0]
        require({k: trace[k] for k in ('from',) if k in trace} == sender
                and trace['result'] == f'0x{value:064x}' and trace['storage']
                and to in trace['code_sha256'], 'GRID_RPC_GETTER_EVIDENCE')
        self.extra[to, data] = ({'to': to, 'data': data, **sender}, trace['result'])

    def _anchor(self, anchor):
        require(isinstance(anchor, dict) and anchor.get('requireCanonical') is True,
                'GRID_RPC_BLOCK_HASH_REQUIRED')
        self.check_anchor(anchor)

    def dispatch(self, method, params):
        if method == 'eth_call':
            call, anchor = params
            key = (call['to'].lower(), call['data'].lower())
            if key in self.extra:
                self._anchor(anchor)
                expected, result = self.extra[key]
                require(call == expected, 'GRID_RPC_CALL_CONTEXT')
                return result
        if method == 'eth_getStorageAt' and self.lock and params[:2] == [self.lock[0], '0xc']:
            self._anchor(params[2])
            return self.lock[1]
        if method == 'eth_getProof':
            address, keys, anchor = params
            self._anchor(anchor)
            require(address.lower() in self.proofs and isinstance(keys, list)
                    and all(re.fullmatch('0x[0-9a-fA-F]{1,64}', key) for key in keys),
                    'GRID_RPC_PROOF_REQUEST')
            proof = self.proofs[address.lower()]
            slots = {int(row['key'], 16): row for row in proof['storageProof']}
            requested = [int(key, 16) for key in keys]
            require(len(set(requested)) == len(requested) and set(requested) <= slots.keys(),
                    'GRID_RPC_MISSING_STORAGE_PROOF')
            return {**proof, 'storageProof': [slots[k] for k in requested]}
        return super().dispatch(method, params)

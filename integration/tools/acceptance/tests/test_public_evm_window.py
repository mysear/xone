import base64
import copy
from contextlib import contextmanager, redirect_stderr, redirect_stdout
import gzip
from io import BytesIO, StringIO
import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch
import urllib.error
import urllib.request

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from current_v2_evidence import provider_id, sha
from public_rpc_smoke import check_public_pool
from public_evm_window import (AVALANCHE_RECEIPT_WITNESS, BASE_STATE_WITNESS, BSC_STATE_WITNESS, BSC_SWAP_WITNESS,
                               ETHEREUM_SWAP_WITNESS, ROOT, OP_STACK_V2_SWAP_TOPIC, OP_STATE_WITNESS, PANCAKE_V3_SWAP_TOPIC,
                               SWAP_WITNESS_FALLBACKS,
                               UNISWAP_V3_SWAP_TOPIC, UNISWAP_V3_SWAP_WITNESSES, V2_SWAP_TOPIC,
                               FinalizedObservations,
                               NumberedArchiveRPC, avalanche_node_rpc, capture, capture_finalized_ancestry, capture_time_key,
                               check_window_pool, config_for,
                               main, op_stack_v2_quote_amounts, replay_quote_observations, replay_report, replay_retained,
                               replay_v3_quoter, state_witness, v3_quote_amounts, verify_journal,
                               verify_pool_witness, verify_quotes, verify_replay, verify_swap_witness, witness_swaps)


def encoded(value):
    return json.dumps(value, separators=(',', ':')).encode()


def block(height, chain='evm:56'):
    return dict(chain_key=chain, number_or_slot=height, hash=f'0x{height:064x}',
                parent_hash=f'0x{height - 1:064x}', timestamp_ms=height * 1000)


def snapshot(ref, sequence):
    reference = dict(block=ref, journal_seq=sequence, online_generation=1, writer_epoch=1, canonical_epoch=1)
    return dict(reference=reference, pools=[dict(id='pool', reserve0=str(sequence))], source='rpc', history_gaps=[])


class PublicWindow(unittest.TestCase):
    def test_v3_swap_witness_checks_signed_deltas_and_protocol_abi(self):
        pool, token0, token1 = ('0x' + digit * 40 for digit in ('a', 'b', 'c'))
        probe = dict(pool=pool, token0=token0, token1=token1, protocol='pancake-v3')
        target = dict(chain_key='evm:56', public_pool_probe=probe)
        initial, traded, last = [block(height) for height in range(20, 23)]
        swap = dict(event_id=f"evm:56/{traded['hash']}/1/2", tx_hash='0x' + 'd' * 64, tx_index=1, log_index=2,
                    pool_id=pool, token0=token0, token1=token1, amount0_in='0', amount1_in='13',
                    amount0_out='8', amount1_out='0')
        records = [dict(reference=dict(block=initial))]
        for ref, facts in ((traded, [swap]), (last, [])):
            records.append(dict(reference=dict(block=ref), normalized_facts=dict(
                schema_version=1, decoder_version='bsc-pancake-swaps/1', blocks=[dict(block=ref, swaps=facts)])))

        def header(ref):
            return dict(number=hex(ref['number_or_slot']), hash=ref['hash'], parentHash=ref['parent_hash'],
                        timestamp=hex(ref['timestamp_ms'] // 1000))

        words = [2**256 - 8, 13, 2**96, 1, 2**256 - 1, 0, 2]
        log = dict(address=pool, removed=False, topics=[PANCAKE_V3_SWAP_TOPIC, '0x' + '0' * 64, '0x' + '0' * 64],
                   transactionHash=swap['tx_hash'], blockHash=traded['hash'], blockNumber='0x15',
                   transactionIndex='0x1', logIndex='0x2', data='0x' + ''.join(f'{word:064x}' for word in words))
        observed = dict(rpc=BSC_SWAP_WITNESS, logs=[log], chain_id='0x38', first_block=header(initial), last_block=header(last))
        self.assertEqual(verify_swap_witness(target, records, observed)['first_swap'], swap)

        words[6] = 2**128
        log['data'] = '0x' + ''.join(f'{word:064x}' for word in words)
        with self.assertRaisesRegex(ValueError, 'PANCAKE_V3_SWAP_WITNESS_ABI'):
            verify_swap_witness(target, records, observed)

        target['chain_key'] = 'evm:8453'
        probe['protocol'] = 'uniswap-v3'
        observed.update(rpc=UNISWAP_V3_SWAP_WITNESSES['evm:8453'], chain_id='0x2105')
        for ref in (initial, traded, last):
            ref['chain_key'] = 'evm:8453'
        for row in records[1:]:
            row['normalized_facts']['decoder_version'] = 'uniswap-v2-v3-swaps/1'
        swap['event_id'] = f"evm:8453/{traded['hash']}/1/2"
        log['topics'][0] = UNISWAP_V3_SWAP_TOPIC
        with self.assertRaisesRegex(ValueError, 'WITNESS_LOG'):
            verify_swap_witness(target, records, observed)
        words = words[:5]
        log['data'] = '0x' + ''.join(f'{word:064x}' for word in words)
        self.assertEqual(verify_swap_witness(target, records, observed)['first_swap'], swap)

        probe['protocol'] = 'aerodrome-v2-volatile'
        for row in records[1:]:
            row['normalized_facts']['decoder_version'] = 'op-stack-v2-v3-swaps/1'
        log['topics'][0] = OP_STACK_V2_SWAP_TOPIC
        log['data'] = '0x' + ''.join(f'{word:064x}' for word in (0, 13, 8, 0))
        self.assertEqual(verify_swap_witness(target, records, observed)['first_swap'], swap)
        log['topics'][0] = V2_SWAP_TOPIC
        with self.assertRaisesRegex(ValueError, 'V2_SWAP_WITNESS_LOG'):
            verify_swap_witness(target, records, observed)

    def test_op_stack_v2_contract_quotes_prove_minimum_input_and_replay_at_exact_hash(self):
        targets = json.loads((ROOT / 'integration/config/chain-targets.json').read_bytes())['targets']
        for name, protocol in (('base', 'aerodrome-v2-volatile'), ('optimism', 'velodrome-v2-volatile')):
            with self.subTest(chain=name):
                target = targets[name]
                probe = target['additional_public_pool_probes'][protocol]
                target = dict(target, public_pool_probe=probe)
                _, chain = config_for(target)
                self.assertTrue(chain['op_stack_swap_journal'])
                self.assertEqual(chain['pools'][0]['stable']['expected_implementation'], probe['implementation'])
                ref = block(22, chain['key'])
                anchor = dict(blockHash=ref['hash'], requireCanonical=True)
                quotes = [{}, dict(requiredSellAmount='5'), {}, dict(requiredSellAmount='8')]
                buy0, buy1 = (10**16, 10**6) if name == 'base' else (10**6, 10**15)
                results = iter([11, buy1 - 1, buy1, 12, buy0 - 1, buy0])
                observed = []

                def read(method, params):
                    self.assertEqual((method, params[0]['to'], params[1]), ('eth_call', probe['pool'], anchor))
                    self.assertTrue(params[0]['data'].startswith('0xf140a35a'))
                    result = f'0x{next(results):064x}'
                    observed.append(dict(request=dict(jsonrpc='2.0', id=1, method=method, params=params),
                                         response=dict(jsonrpc='2.0', id=1, result=result)))
                    return result

                verify = lambda rpc: op_stack_v2_quote_amounts(target, ref, quotes, rpc)
                self.assertEqual(verify(read), [11, 5, 12, 8])
                self.assertEqual(replay_quote_observations(observed, 6, verify), [11, 5, 12, 8])
                wrong_hash = copy.deepcopy(observed)
                wrong_hash[0]['request']['params'][1]['blockHash'] = '0x' + '00' * 32
                with self.assertRaisesRegex(ValueError, 'PUBLIC_WINDOW_QUOTER_REQUEST'):
                    replay_quote_observations(wrong_hash, 6, verify)
                observed[1]['response']['result'] = f'0x{buy1:064x}'
                with self.assertRaisesRegex(ValueError, 'PUBLIC_WINDOW_OP_STACK_V2_INPUT_BOUNDARY'):
                    replay_quote_observations(observed, 6, verify)

    def test_op_stack_v2_pool_witness_reads_the_pinned_clone_and_state(self):
        targets = json.loads((ROOT / 'integration/config/chain-targets.json').read_bytes())['targets']
        target = targets['base']
        probe = target['additional_public_pool_probes']['aerodrome-v2-volatile']
        target = dict(target, public_pool_probe=probe)
        path = ROOT / 'chain-parser-go/test/fixtures/native-catalog-replay/base-v2-swaps-65027083.json.gz'
        evidence = json.loads(gzip.decompress(path.read_bytes()))
        state = evidence['state']
        header = evidence['block']
        ref = dict(chain_key=target['chain_key'], number_or_slot=int(header['number'], 16),
                   hash=header['hash'], parent_hash=header['parentHash'], timestamp_ms=int(header['timestamp'], 16) * 1000)
        tokens = {'0x0dfe1681': probe['token0'], '0xd21220a7': probe['token1']}

        def exchange(_url, request, method):
            params = request['params']
            if method == 'eth_chainId':
                result = '0x2105'
            elif method == 'eth_getBlockByNumber':
                self.assertIn(params, [['0x0', False], [header['number'], False]])
                result = evidence['genesis'] if params[0] == '0x0' else header
            else:
                self.assertEqual(params[1], dict(blockHash=ref['hash'], requireCanonical=True))
                if method == 'eth_getCode':
                    result = state[f'{method}:{params[0]}']
                else:
                    call = params[0]
                    data = call['data']
                    result = ('0x' + tokens[data][2:].zfill(64) if data in tokens else
                              state[f"{method}:{call['to']}:{data}"])
            return dict(result=result, id=request['id'], jsonrpc='2.0')

        checked = check_public_pool(target, ref, ['https://state.example'], exchange=exchange)
        self.assertEqual(checked['contract_state'], dict(reserve0='193653115921722515089',
            reserve1='322729444864', rate0='1000000000000000000', rate1='1000000', fee_numerator=30))
        state[f"eth_call:{probe['factory']}:0xb187bd26"] = f'0x{1:064x}'
        with self.assertRaisesRegex(RuntimeError, 'OP_STACK_POOL_FACTORY'):
            check_public_pool(target, ref, ['https://state.example'], exchange=exchange)

    def test_relayed_window_requires_two_public_finalized_observations(self):
        target = json.loads((ROOT / 'integration/config/chain-targets.json').read_bytes())['targets']['base']
        target = dict(target, public_pool_probe=target['additional_public_pool_probes']['aerodrome-v2-volatile'])
        config, chain = config_for(target)
        chain['rpc_urls'] = ['http://127.0.0.1:3001', 'http://127.0.0.1:3002']
        online = dict(first={}, last=snapshot(block(20, chain['key']), 3), records=[])
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            (directory / 'config-dev.yaml').write_bytes(encoded(config))
            for relay in (None, dict(rpc_urls=['https://one.example', 'https://two.example'], observed_finalized=[20, 19])):
                (directory / 'online-window.json').write_bytes(encoded(dict(online, historical_relay=relay)))
                with self.assertRaisesRegex(ValueError, 'PUBLIC_WINDOW_RETAINED_RELAY_SOURCE'):
                    replay_retained(Path('unused'), directory, target, 2, True)

    def test_l2_swap_witness_keeps_sources_pinned_and_disagreements_terminal(self):
        for chain in ('evm:10', 'evm:42161'):
            with self.subTest(chain=chain):
                primary = UNISWAP_V3_SWAP_WITNESSES[chain]
                independent = SWAP_WITNESS_FALLBACKS[chain, 'uniswap-v3']
                pool, token0, token1 = ('0x' + digit * 40 for digit in ('a', 'b', 'c'))
                target = dict(chain_key=chain, public_pool_probe=dict(
                    pool=pool, token0=token0, token1=token1, protocol='uniswap-v3'))
                initial, traded, last = (block(height, chain) for height in range(20, 23))
                swap = dict(event_id=f"{chain}/{traded['hash']}/1/2", tx_hash='0x' + 'd' * 64,
                            tx_index=1, log_index=2, pool_id=pool, token0=token0, token1=token1,
                            amount0_in='0', amount1_in='13', amount0_out='8', amount1_out='0')
                records = [dict(reference=dict(block=initial))]
                for ref, facts in ((traded, [swap]), (last, [])):
                    records.append(dict(reference=dict(block=ref), normalized_facts=dict(schema_version=1,
                        decoder_version='uniswap-v2-v3-swaps/1', blocks=[dict(block=ref, swaps=facts)])))
                words = (2**256 - 8, 13, 2**96, 1, 2**256 - 1)
                log = dict(address=pool, removed=False,
                           topics=[UNISWAP_V3_SWAP_TOPIC, '0x' + '0' * 64, '0x' + '0' * 64],
                           transactionHash=swap['tx_hash'], blockHash=traded['hash'], blockNumber='0x15',
                           transactionIndex='0x1', logIndex='0x2', data='0x' + ''.join(f'{x:064x}' for x in words))

                def header(ref):
                    return dict(number=hex(ref['number_or_slot']), hash=ref['hash'], parentHash=ref['parent_hash'],
                                timestamp=hex(ref['timestamp_ms'] // 1000))

                responses = ([log], hex(int(chain.split(':')[1])), header(initial), header(last))
                with patch('public_evm_window.rpc', side_effect=[ValueError('HTTP 403'), *responses]) as fetch:
                    report, observations = witness_swaps(target, records)
                    self.assertEqual([call.args[0] for call in fetch.call_args_list], [primary] + [independent] * 4)
                    self.assertEqual(report['rpc'], independent)
                    self.assertEqual(verify_swap_witness(target, records, observations), report)
                    with self.assertRaisesRegex(ValueError, 'V2_SWAP_WITNESS_PROVIDER'):
                        verify_swap_witness(target, records, dict(observations, rpc='https://outside.example'))
                with patch('public_evm_window.rpc', side_effect=[[], *responses[1:]]) as fetch:
                    with self.assertRaisesRegex(ValueError, 'V2_SWAP_WITNESS_EMPTY'):
                        witness_swaps(target, records, owner_urls=[primary])
                    self.assertEqual([call.args[0] for call in fetch.call_args_list], [independent] * 4)

    def test_swap_log_queries_cover_the_numbered_window_without_crossing_page_boundaries(self):
        chain = 'evm:42161'
        pool = '0x' + 'a' * 40
        target = dict(chain_key=chain, public_pool_probe=dict(pool=pool, protocol='uniswap-v3'))
        first, last = (snapshot(block(height, chain), sequence) for height, sequence in ((20, 1), (237, 218)))
        pages = ([], [dict(logIndex='0x1')], [], [dict(logIndex='0x2')])
        responses = (*pages, '0xa4b1', {}, {})
        with patch('public_evm_window.rpc', side_effect=responses) as fetch, \
                patch('public_evm_window.verify_swap_witness', return_value={}) as verify:
            _, observations = witness_swaps(target, [first, last])
            self.assertEqual(observations['logs'], [*pages[1], *pages[3]])
            self.assertEqual([call.args[1:] for call in fetch.call_args_list[:4]], [
                ('eth_getLogs', [dict(address=pool, topics=[UNISWAP_V3_SWAP_TOPIC],
                                      fromBlock=hex(start), toBlock=hex(end))])
                for start, end in ((21, 84), (85, 148), (149, 212), (213, 237))])
            verify.assert_called_once_with(target, [first, last], observations)
        with patch('public_evm_window.rpc', side_effect=[[{'logIndex': '0x0'}], ValueError('HTTP 403'), *responses]) as fetch, \
                patch('public_evm_window.verify_swap_witness', return_value={}):
            _, observations = witness_swaps(target, [first, last])
            fallback = SWAP_WITNESS_FALLBACKS[chain, 'uniswap-v3']
            self.assertEqual(observations['rpc'], fallback)
            self.assertEqual(observations['logs'], [*pages[1], *pages[3]])
            self.assertEqual(fetch.call_args_list[2].args[1:], fetch.call_args_list[0].args[1:])
        with patch('public_evm_window.rpc') as fetch:
            with self.assertRaisesRegex(ValueError, 'V2_SWAP_WITNESS_RANGE'):
                witness_swaps(target, [first, snapshot(block(277, chain), 258)])
            fetch.assert_not_called()

    def test_polygon_witness_keeps_legacy_batch_layout(self):
        targets = json.loads((ROOT / 'integration/config/chain-targets.json').read_bytes())['targets']
        _, current = config_for(targets['polygon'])
        self.assertTrue(current['uniswap_v3_journal'])
        self.assertTrue(current['pools'][0]['v3']['tick_read_multicall'])
        self.assertEqual(state_witness(current)['pools'][0]['v3']['multicall_witness'], 'evm:137')
        legacy = copy.deepcopy(current)
        profile = legacy['pools'][0]['v3']
        profile.pop('tick_read_multicall')
        profile['tick_read_batch_size'] = 10
        self.assertEqual(state_witness(legacy)['pools'][0]['v3'], profile)

    def test_avalanche_node_mode_uses_bootstrapped_mainnet_node_with_independent_witness(self):
        base = 'http://127.0.0.1:9650'
        node = base + '/ext/bc/C/rpc'
        with patch('public_evm_window.rpc_wire') as wire:
            replies = [{'networkID': '1'}, {'isBootstrapped': True}, {'isBootstrapped': True}, '0xa86a']
            wire.side_effect = [encoded(dict(jsonrpc='2.0', id=1, result=result)) for result in replies]
            self.assertEqual(avalanche_node_rpc(base + '/'), node)
        self.assertEqual([(call.args[0], call.args[1]['method'], call.args[1]['params'], call.kwargs)
                          for call in wire.call_args_list], [
            (base + '/ext/info', 'info.getNetworkID', {}, {'loopback': True}),
            (base + '/ext/info', 'info.isBootstrapped', {'chain': 'P'}, {'loopback': True}),
            (base + '/ext/info', 'info.isBootstrapped', {'chain': 'C'}, {'loopback': True}),
            (node, 'eth_chainId', [], {'loopback': True}),
        ])
        target = json.loads((ROOT / 'integration/config/chain-targets.json').read_bytes())['targets']['avalanche']
        _, chain = config_for(target, node_rpc_url=node)
        self.assertEqual(chain['rpc_urls'], [node, AVALANCHE_RECEIPT_WITNESS])
        with self.assertRaisesRegex(ValueError, 'PUBLIC_WINDOW_CONFIG'):
            config_for(target, [node, AVALANCHE_RECEIPT_WITNESS])

    def test_avalanche_node_mode_rejects_missing_c_bootstrap_before_launching_owner(self):
        replies = [{'networkID': '1'}, {'isBootstrapped': True}, {'isBootstrapped': False}]
        with (
            patch('public_evm_window.window_rpc', side_effect=replies),
            patch('public_evm_window.capture') as capture,
            redirect_stderr(StringIO()) as errors,
        ):
            result = main(['--chain', 'avalanche', '--avalanche-node', 'http://127.0.0.1:9650'])
        self.assertEqual(result, 1)
        self.assertIn('AVALANCHE_NODE_NOT_BOOTSTRAPPED_C', errors.getvalue())
        capture.assert_not_called()

    def test_avalanche_node_mode_validates_origin_and_mainnet_before_any_chain_rpc(self):
        with patch('public_evm_window.window_rpc') as read:
            for url in ('http://192.0.2.10:9650', 'http://user@127.0.0.1', 'https://node.example/?query=1'):
                with self.subTest(url=url), self.assertRaisesRegex(ValueError, 'AVALANCHE_NODE_URL'):
                    avalanche_node_rpc(url)
            read.assert_not_called()
            read.return_value = {'networkID': '5'}
            with self.assertRaisesRegex(ValueError, 'AVALANCHE_NODE_NETWORK'):
                avalanche_node_rpc('https://node.example')
            read.assert_called_once_with('https://node.example/ext/info', 'info.getNetworkID', {})

    def test_v3_quote_witness_binds_numbered_block_factory_and_all_calldata(self):
        chain = 'evm:137'
        ref = block(200, chain)
        factory = '0x' + '11' * 20
        probe = dict(protocol='uniswap-v3', factory=factory, token0='0x' + '22' * 20,
                     token1='0x' + '33' * 20, fee_numerator=500)
        target = dict(chain_key=chain, public_pool_probe=probe)
        header = dict(number=hex(200), hash=ref['hash'], parentHash=ref['parent_hash'], timestamp=hex(200))
        values = iter([header, '0x' + factory[2:].zfill(64),
                       *(f'0x{amount:064x}' + '0' * 192 for amount in [11, 22, 33, 44]), header])
        records = []

        def read(method, params):
            result = next(values)
            records.append(dict(request=dict(jsonrpc='2.0', id=1, method=method, params=params),
                                response=dict(jsonrpc='2.0', id=1, result=result)))
            return result

        self.assertEqual(v3_quote_amounts(target, ref, read), [11, 22, 33, 44])
        self.assertEqual(replay_v3_quoter(target, ref, records), [11, 22, 33, 44])
        for cause, index in [('BLOCK', 6), ('FACTORY', 1), ('REQUEST', 3)]:
            with self.subTest(cause=cause), self.assertRaisesRegex(ValueError, f'PUBLIC_WINDOW_QUOTER_{cause}'):
                changed = copy.deepcopy(records)
                if cause == 'BLOCK':
                    changed[index]['response']['result']['hash'] = '0x' + 'ff' * 32
                elif cause == 'FACTORY':
                    changed[index]['response']['result'] = '0x' + '00' * 32
                else:
                    changed[index]['request']['params'][0]['data'] = '0xc6a5026a'
                replay_v3_quoter(target, ref, changed)

    def test_pancake_quote_replay_requires_two_matching_pool_bound_sources(self):
        targets = json.loads((ROOT / 'integration/config/chain-targets.json').read_bytes())['targets']
        bsc = targets['bsc']
        probe = bsc['additional_public_pool_probes']['pancake-v3']
        target = dict(bsc, public_pool_probe=probe)
        config, owner_chain = config_for(target)
        self.assertTrue(owner_chain['pools'][0]['v3']['tick_read_multicall'])
        first_url, second_url = 'https://first-quoter.example', 'https://second-quoter.example'
        ref = block(200)
        header = dict(number=hex(200), hash=ref['hash'], parentHash=ref['parent_hash'], timestamp=hex(200))
        values = iter([header, '0x' + probe['factory'][2:].zfill(64), '0x' + probe['pool'][2:].zfill(64),
                       *(f'0x{amount:064x}' + '0' * 192 for amount in [11, 22, 33, 44]), header])
        observations = []

        def read(method, params):
            result = next(values)
            observations.append(dict(request=dict(jsonrpc='2.0', id=1, method=method, params=params),
                                     response=dict(jsonrpc='2.0', id=1, result=result)))
            return result

        self.assertEqual(v3_quote_amounts(target, ref, read), [11, 22, 33, 44])
        record = dict(reference=dict(block=ref))
        online = dict(first=record, last=record, records=[record], pool_checks=[], quotes=[],
                      quoter_rpc_urls=[first_url, second_url],
                      quoter_observations={first_url: observations, second_url: copy.deepcopy(observations)})
        with (patch('public_evm_window.replay', return_value={}),
              patch('public_evm_window.verify_quotes') as verify):
            report = replay_report(None, Path('/private'), config, owner_chain, online)
            self.assertEqual(report['quoter_rpc_urls'], online['quoter_rpc_urls'])
            self.assertEqual(verify.call_args.kwargs['quoter_amounts'], [11, 22, 33, 44])
            for error, index, result in (('POOL', 2, '0x' + '0' * 64),
                                         ('DISAGREEMENT', 3, f'0x{12:064x}' + '0' * 192)):
                changed = copy.deepcopy(online)
                changed['quoter_observations'][second_url][index]['response']['result'] = result
                with self.subTest(error=error), self.assertRaisesRegex(ValueError, f'PUBLIC_WINDOW_QUOTER_{error}'):
                    replay_report(None, Path('/private'), config, owner_chain, changed)
            one_host = dict(online, quoter_rpc_urls=[first_url, first_url + '/alternate'],
                            quoter_observations={first_url: observations, first_url + '/alternate': observations})
            with self.assertRaisesRegex(ValueError, 'PUBLIC_WINDOW_QUOTER_SOURCES'):
                replay_report(None, Path('/private'), config, owner_chain, one_host)
            online['quoter_observations'].pop(second_url)
            with self.assertRaisesRegex(ValueError, 'PUBLIC_WINDOW_QUOTER_SOURCES'):
                replay_report(None, Path('/private'), config, owner_chain, online)

    def test_quotes_reject_wrong_direction_snapshot_and_exact_out_rounding(self):
        probe = dict(protocol='uniswap-v2-complete', pool='pool', token0='a', token1='b',
                     fee_denominator=1000, fee_numerator=0)
        target = dict(chain_key='evm:1', public_pool_probe=probe)
        ref = dict(block=block(12, 'evm:1'), journal_seq=3)
        record = dict(reference=ref, pools=[dict(pool_id='pool', reserve0=str(2 * 10**18),
                                                reserve1=str(4 * 10**18))])
        quotes = []
        for forward, buy, sell in ((True, '1333333333333333333', '666666666666666667'),
                                   (False, '400000000000000000', '4000000000000000001')):
            base = dict(chainKey='evm:1', snapshotRef=ref, estimateOnly=True)
            edges = [dict(pool_id='pool', protocol=probe['protocol'],
                          zero_for_one=forward, to='b' if forward else 'a')]
            tokens = ['a', 'b'] if forward else ['b', 'a']
            path = dict(edges=edges, tokens=tokens, amount_in=str(10**18), amount_out=buy)
            exact_in = dict(path=path, amount_in=str(10**18), amount_out=buy)
            exact_out = dict(edges=edges, tokens=tokens, amount_in=sell, amount_out=str(10**18))
            quotes.append(dict(base, kind='EXACT_IN', routes=[exact_in],
                               consumedIn=str(10**18), grossBuyAmount=buy, refund='0'))
            quotes.append(dict(base, kind='EXACT_OUT', routes=[exact_out], buyAmount=str(10**18),
                               inputBudget=str(10**30), maxSellAmount=str(10**30),
                               unusedInputBudget=str(10**30 - int(sell)), refund='0',
                               requiredSellAmount=sell, grossBuyAmount=str(10**18)))
        verify_quotes(target, record, quotes)
        for code, index, replacement in (
                ('AMOUNT', 3, dict(requiredSellAmount=str(4 * 10**18))),
                ('ROUTE', 2, dict(routes=quotes[0]['routes'])),
                ('ROUTE', 1, dict(routes=[dict(quotes[1]['routes'][0], tokens=['b', 'a'])])),
                ('ROUTE_AMOUNT', 0, dict(routes=[dict(quotes[0]['routes'][0], amount_out='0')])),
                ('ROUTE_AMOUNT', 3, dict(routes=[dict(quotes[3]['routes'][0], amount_in=str(4 * 10**18))])),
                ('INPUT_BUDGET', 1, dict(unusedInputBudget='0')),
                ('SNAPSHOT', 0, dict(snapshotRef=dict(ref, journal_seq=2)))):
            with self.subTest(code=code), self.assertRaisesRegex(ValueError, f'PUBLIC_WINDOW_QUOTE_{code}'):
                changed = list(quotes)
                changed[index] = dict(quotes[index], **replacement)
                verify_quotes(target, record, changed)

    def test_optimism_successor_can_cover_a_skipped_finalized_height(self):
        chain = dict(key='evm:10', rpc_urls=[], native_proof=dict(max_lookahead=0))
        heads = FinalizedObservations(Path('/unused'), chain, {})
        target = snapshot(block(12, chain['key']), 3)
        witness = dict(block=block(200, chain['key']), provider_id='provider',
                       record_sha256='a' * 64, captured_at='2026-11-30T00:00:00Z')
        heads.finalized[200].append(witness)
        self.assertIsNone(heads.find(target))
        self.assertEqual(heads.successor(target), witness)

    def test_ethereum_and_polygon_successor_can_cover_a_skipped_finalized_height(self):
        for key in ('evm:1', 'evm:137'):
            with self.subTest(key=key):
                chain = dict(key=key, rpc_urls=[], native_proof=dict(max_lookahead=0))
                heads = FinalizedObservations(Path('/unused'), chain, {})
                target = snapshot(block(12, key), 3)
                witness = dict(block=block(33, key), provider_id='provider',
                               record_sha256='a' * 64, captured_at='2026-12-01T00:00:00Z')
                heads.finalized[140].append(dict(witness, block=block(140, key)))
                self.assertIsNone(heads.successor(target))
                heads.finalized[33].append(witness)
                self.assertIsNone(heads.find(target))
                self.assertEqual(heads.successor(target), witness)

    def test_l2_successor_and_numbered_headers_for_skipped_finalized_height(self):
        chain = dict(key='evm:8453', rpc_urls=['https://one.example'],
                     native_proof=dict(max_lookahead=0))
        config = dict(state=dict(path='/unused'), journal=dict(raw_evidence={}))
        target = snapshot(block(12, chain['key']), 3)
        terminal = block(142, chain['key'])
        witness = dict(block=terminal, provider_id=provider_id(chain['rpc_urls'][0]),
                       record_sha256='a' * 64, captured_at='2026-11-29T00:00:00Z')
        heads = FinalizedObservations(Path('/unused'), chain, {})
        heads.finalized[142].append(witness)
        self.assertEqual(heads.successor(target), witness)

        def read_header(url, method, params):
            self.assertEqual((url, method, params[1]), (chain['rpc_urls'][0], 'eth_getBlockByNumber', False))
            ref = block(int(params[0], 16), chain['key'])
            return dict(hash=ref['hash'], parentHash=ref['parent_hash'], number=params[0])

        with tempfile.TemporaryDirectory() as tmp, patch.object(FinalizedObservations, 'scan'), \
                patch('public_evm_window.rpc', side_effect=read_header):
            path, _ = capture_finalized_ancestry(Path(tmp), config, chain, target, witness)
            self.assertEqual([int(json.loads(line)['number'], 16) for line in path.read_bytes().splitlines()],
                             list(range(12, 143)))

        def wrong_parent(url, method, params):
            header = read_header(url, method, params)
            if params[0] == hex(21):
                header['parentHash'] = block(18)['hash']
            return header

        with tempfile.TemporaryDirectory() as tmp, patch.object(FinalizedObservations, 'scan'), \
                patch('public_evm_window.rpc', side_effect=wrong_parent):
            with self.assertRaisesRegex(ValueError, 'PUBLIC_WINDOW_FINALIZED_ANCESTRY_LINK'):
                capture_finalized_ancestry(Path(tmp), config, chain, target, witness)
            self.assertEqual(list(Path(tmp).iterdir()), [])

    def test_avalanche_successor_must_have_settled_the_window_end(self):
        chain = dict(key='evm:43114', rpc_urls=[], native_proof=dict(max_lookahead=8))
        heads = FinalizedObservations(Path('/unused'), chain, {})
        target = snapshot(block(12, chain['key']), 3)

        def observation(height):
            return dict(block=block(height, chain['key']), provider_id='one', record_sha256='a' * 64,
                        captured_at='2026-11-29T00:00:00Z')

        heads.finalized[11].append(observation(13))
        heads.finalized[139].append(observation(140))
        self.assertIsNone(heads.successor(target))
        eligible = observation(15)
        heads.finalized[13].extend([observation(16), eligible])
        self.assertEqual(heads.successor(target), eligible)

    def test_avalanche_successor_headers_are_fetched_by_parent_hash(self):
        chain = dict(key='evm:43114', rpc_urls=['https://one.example', 'https://two.example'],
                     native_proof=dict(max_lookahead=8))
        config = dict(state=dict(path='/unused'), journal=dict(raw_evidence={}))
        target = snapshot(block(12, chain['key']), 3)
        terminal = block(14, chain['key'])
        digest = 'a' * 64
        successor = dict(block=terminal, provider_id=provider_id(chain['rpc_urls'][1]), record_sha256=digest)
        raw = [dict(hash=b['hash'], parentHash=b['parent_hash'], number=hex(h))
               for h in range(12, 15) for b in [block(h, chain['key'])]]

        with tempfile.TemporaryDirectory() as tmp, patch.object(FinalizedObservations, 'scan'), \
                patch('public_evm_window.rpc', side_effect=[ValueError('throttle'), *reversed(raw)]) as fetch:
            path, witness = capture_finalized_ancestry(Path(tmp), config, chain, target, successor)
            self.assertEqual(witness, digest)
            self.assertEqual([json.loads(line) for line in path.read_text().splitlines()], raw)
            self.assertEqual([call.args for call in fetch.call_args_list], [
                (chain['rpc_urls'][url], 'eth_getBlockByHash', [raw[header]['hash'], False])
                for url, header in [(1, 2), (0, 2), (1, 1), (1, 0)]
            ])

        with tempfile.TemporaryDirectory() as tmp, patch.object(FinalizedObservations, 'scan'), \
                patch('public_evm_window.rpc', side_effect=reversed(raw)):
            target['reference']['block']['hash'] = block(170, chain['key'])['hash']
            with self.assertRaisesRegex(ValueError, 'PUBLIC_WINDOW_FINALIZED_ANCESTRY_ENDPOINT'):
                capture_finalized_ancestry(Path(tmp), config, chain, target, successor)
            self.assertEqual(list(Path(tmp).iterdir()), [])

    def test_avalanche_journal_requires_each_execution_block_in_settlement(self):
        first, last = snapshot(block(10, 'evm:43114'), 1), snapshot(block(12, 'evm:43114'), 2)
        baseline = dict(kind='ONLINE_BASELINE_COMMIT', reference=first['reference'], pools=first['pools'],
                        record_id='evm:43114/1/1', payload_hash='a' * 64)
        commit = dict(kind='BLOCK_COMMIT', reference=last['reference'], pools=last['pools'],
                      record_id='evm:43114/1/2', payload_hash='b' * 64)
        with self.assertRaisesRegex(ValueError, 'PUBLIC_WINDOW_JOURNAL_DISCONTINUITY'):
            verify_journal(first, last, [baseline, commit], 1)
        for decoder in ('avalanche-settled-swaps/1', 'avalanche-lfj-v21-settled-swaps/1'):
            with self.subTest(decoder=decoder):
                commit['normalized_facts'] = dict(decoder_version=decoder,
                                                 blocks=[dict(block=block(h, 'evm:43114'), swaps=[]) for h in (11, 12)])
                verify_journal(first, last, [baseline, commit], 1)
                commit['normalized_facts']['blocks'].pop(0)
                with self.assertRaisesRegex(ValueError, 'PUBLIC_WINDOW_JOURNAL_DISCONTINUITY'):
                    verify_journal(first, last, [baseline, commit], 1)

    def test_window_configuration_is_shared_with_replay_and_reported(self):
        endpoints = ['https://primary.example', 'https://secondary.example']
        args = ['--chain', 'optimism', '--max-finalized-age-seconds', '2400',
                '--max-tail-blocks', '512', '--block-stage-workers', '4', '--poll-interval-ms', '10300',
                '--raw-evidence-max-mib', '2048', '--rpc-urls', *endpoints]
        output = StringIO()
        with patch('public_evm_window.capture', return_value=({}, {}, [], {}, None, None)) as collect, \
                patch('public_evm_window.check_snapshot', return_value={}) as check, \
                patch('public_evm_window.replay', return_value={}) as replay, redirect_stdout(output):
            self.assertEqual(main(args), 0)
        config = collect.call_args.args[1]
        self.assertIs(replay.call_args.args[2], config)
        self.assertEqual(config['startup']['max_tail_blocks'], 512)
        self.assertEqual(config['journal']['poll_interval_ms'], 10300)
        self.assertEqual(config['journal']['raw_evidence']['max_bytes'], 2 << 30)
        self.assertEqual(config['chains'][0]['block_stage_workers'], 4)
        self.assertEqual(config['chains'][0]['rpc_urls'], endpoints)
        self.assertEqual(check.call_args.args[3], 2400000)
        report = json.loads(output.getvalue())
        self.assertEqual((report['max_baseline_age_ms'], report['max_tail_blocks'], report['block_stage_workers'],
                          report['poll_interval_ms']), (2400000, 512, 4, 10300))
        self.assertEqual(report['raw_evidence_max_bytes'], 2 << 30)

    def test_ethereum_uniswap_v3_probe_is_selected_for_capture_and_replay(self):
        args = ['--chain', 'ethereum', '--pool-protocol', 'uniswap-v3']
        with patch('public_evm_window.capture', return_value=({}, {}, [], {}, None, None)) as capture_window, \
                patch('public_evm_window.check_window_pool', return_value={}), \
                patch('public_evm_window.replay', return_value={}), redirect_stdout(StringIO()):
            self.assertEqual(main(args), 0)
        config, target = capture_window.call_args.args[1:3]
        pool, = config['chains'][0]['pools']
        self.assertEqual(pool['id'], target['public_pool_probe']['pool'])
        self.assertEqual(pool['protocol'], 'uniswap-v3')
        self.assertTrue(pool['v3']['tick_read_multicall'])
        self.assertNotIn('tick_read_batch_size', pool['v3'])
        self.assertEqual(state_witness(config['chains'][0])['pools'][0]['v3']['multicall_witness'], 'evm:1')
        with patch('public_evm_window.replay_retained', return_value={}) as replay, redirect_stdout(StringIO()):
            self.assertEqual(main([*args, '--replay-directory', '.']), 0)
        self.assertEqual(replay.call_args.args[2], target)

    def test_raw_archive_budget_must_fit_both_owner_and_replay(self):
        for budget in ('1', '4097'):
            with self.subTest(budget=budget), patch('public_evm_window.capture') as collect, \
                    redirect_stderr(StringIO()) as errors, self.assertRaises(SystemExit) as failure:
                main(['--raw-evidence-max-mib', budget])
            self.assertEqual(failure.exception.code, 2)
            self.assertIn('--raw-evidence-max-mib must be between', errors.getvalue())
            collect.assert_not_called()

    def test_rpc_urls_must_be_distinct_https_and_overrides_require_a_capture(self):
        https = 'https://public.example'
        for endpoints in ([https, https], [https, 'http://other.example']):
            with self.subTest(endpoints=endpoints), patch('public_evm_window.capture') as collect, \
                    redirect_stderr(StringIO()) as errors:
                self.assertEqual(main(['--rpc-urls', *endpoints]), 1)
                self.assertIn('PUBLIC_WINDOW_CONFIG', errors.getvalue())
                collect.assert_not_called()
        for override in (['--rpc-urls', https, 'https://other.example'], ['--poll-interval-ms', '10300'],
                         ['--raw-evidence-max-mib', '2048']):
            with self.subTest(override=override), patch('public_evm_window.replay_retained') as replay, \
                    redirect_stderr(StringIO()), self.assertRaises(SystemExit) as failure:
                main(['--replay-directory', '/unused', *override])
            self.assertEqual(failure.exception.code, 2)
            replay.assert_not_called()

    def test_multicall_is_shared_between_capture_and_replay(self):
        for name in ('base', 'arbitrum'):
            with self.subTest(chain=name), \
                    patch('public_evm_window.capture', return_value=({}, {}, [], {}, None, None)) as collect, \
                    patch('public_evm_window.check_snapshot', return_value={}), \
                    patch('public_evm_window.replay', return_value={}) as replay, redirect_stdout(StringIO()):
                self.assertEqual(main(['--chain', name]), 0)
                chain = replay.call_args.args[3]
                self.assertIs(chain, collect.call_args.args[1]['chains'][0])
                self.assertTrue(chain['pools'][0]['v3']['tick_read_multicall'])
                self.assertNotIn('tick_read_batch_size', chain['pools'][0]['v3'])
                self.assertEqual(chain['rpc_retry']['max_attempts'], 4)

    def test_ethereum_window_prefers_the_proof_capable_source(self):
        with patch('public_evm_window.capture', return_value=({}, {}, [], {}, None, None)) as collect, \
                patch('public_evm_window.check_snapshot', return_value={}) as check, \
                patch('public_evm_window.replay', return_value={}) as replay, redirect_stdout(StringIO()):
            self.assertEqual(main(['--chain', 'ethereum']), 0)
        config = collect.call_args.args[1]
        self.assertIs(config, replay.call_args.args[2])
        chain, = config['chains']
        primary, secondary = chain['rpc_urls']
        self.assertEqual(primary, 'https://eth.drpc.org')
        self.assertEqual(secondary, 'https://ethereum-rpc.publicnode.com')
        self.assertEqual(check.call_args.args[1]['rpc_urls'], [secondary])
        self.assertEqual(config['journal']['poll_interval_ms'], 12000)
        self.assertEqual(chain['pools'][0]['protocol'], 'uniswap-v2-complete')
        self.assertTrue(chain['uniswap_v2_complete_journal'])

    def test_capture_retains_online_window_on_replay_failure(self):
        first, last = snapshot(block(10), 1), snapshot(block(13), 4)
        records = [dict(kind='ONLINE_BASELINE_COMMIT', reference=first['reference'])]
        first_check, last_check = dict(height=10), dict(height=13)
        with tempfile.TemporaryDirectory() as tmp:
            retained = Path(tmp) / 'capture'
            args = ['--capture-directory', str(retained)]
            with patch('public_evm_window.capture', return_value=(first, last, records, first_check, None, None)) as collect, \
                    patch('public_evm_window.check_snapshot', return_value=last_check), \
                    patch('public_evm_window.replay', side_effect=RuntimeError('REPLAY_FAILED')), \
                    redirect_stderr(StringIO()):
                self.assertEqual(main(args), 1)
                self.assertEqual(main(args), 1)
            collect.assert_called_once()
            stored = json.loads((retained / 'online-window.json').read_bytes())
            self.assertEqual(stored, dict(first=first, last=last, records=records, pool_checks=[first_check, last_check]))
            self.assertEqual(retained.stat().st_mode & 0o077, 0)

    def test_capture_retains_successor_proof_for_offline_replay(self):
        with tempfile.TemporaryDirectory() as tmp:
            retained = Path(tmp) / 'capture'
            args = ['--chain', 'avalanche', '--capture-directory', str(retained)]
            successor = dict(record_sha256='a' * 64)
            ancestry = retained / 'finalized-ancestry.ndjson', successor['record_sha256']
            with patch('public_evm_window.capture', return_value=({}, {}, [], {}, successor, None)), \
                    patch('public_evm_window.check_snapshot', return_value={}), \
                    patch('public_evm_window.capture_finalized_ancestry', return_value=ancestry) as collect, \
                    patch('public_evm_window.replay', return_value={}) as replay, redirect_stdout(StringIO()):
                self.assertEqual(main(args), 0)
            self.assertEqual(collect.call_args.args[-1], successor)
            self.assertEqual(replay.call_args.kwargs['ancestry'], ancestry)
            stored = json.loads((retained / 'online-window.json').read_bytes())
            self.assertEqual(stored['finalized_ancestry_head'], ancestry[1])

    def test_pool_witness_replays_wire_responses_and_rejects_changes(self):
        target = json.loads((ROOT / 'integration/config/chain-targets.json').read_bytes())['targets']['bsc']
        _, chain = config_for(target, ['https://one.example', 'https://two.example'])
        probe = target['public_pool_probe']
        witness = state_witness(chain)
        expected = block(10)
        header = dict(number='0xa', hash=expected['hash'], parentHash=expected['parent_hash'], timestamp='0xa')
        snap = snapshot(expected, 1)
        snap['reference']['owner_service'] = target['owner']
        snap['pools'] = [dict(pool_id=probe['pool'], chain_key=chain['key'], protocol=probe['protocol'],
                              token0=probe['token0'], token1=probe['token1'], reserve0='17', reserve1='23')]
        words = {'0x0dfe1681': [int(probe['token0'], 16)], '0xd21220a7': [int(probe['token1'], 16)],
                 '0xc45a0155': [int(probe['factory'], 16)], '0x0902f1ac': [17, 23, 0]}
        code = b'\x60\x00'
        probe['runtime_sha256'] = sha(code)

        def fetch(_url, request, method):
            params = request['params']
            if method == 'eth_chainId':
                value = hex(target['chain_id'])
            elif method == 'eth_getBlockByNumber' and params[0] == '0x0':
                raise ValueError('provider requires a block hash for genesis')
            elif method == 'eth_getBlockByHash':
                value = dict(number='0x0', hash=target['genesis_hash'])
            elif method == 'eth_getBlockByNumber':
                value = header
            elif method == 'eth_getCode':
                value = '0x' + code.hex()
            else:
                self.assertEqual(method, 'eth_call')
                value = '0x' + ''.join(f'{word:064x}' for word in words[params[0]['data']])
            return json.dumps(dict(jsonrpc='2.0', id=request['id'], result=value)).encode() + b'\r\n'

        with patch('public_evm_window.rpc_wire', side_effect=fetch), patch('public_rpc_smoke.time.time', return_value=10):
            check = check_window_pool(target, witness, snap, 1000)
        records = check.pop('rpc_records')
        with patch('public_rpc_smoke.rpc_wire') as upstream:
            verify_pool_witness(target, chain, check, records)
            upstream.assert_not_called()
        self.assertTrue(records[0]['response'].endswith('\r\n'))
        self.assertIsNone(records[1]['response'])

        changed = copy.deepcopy(records)
        changed[0]['response'] = changed[0]['response'].strip()
        with self.assertRaisesRegex(ValueError, 'PUBLIC_WINDOW_POOL_WITNESS_RESPONSE'):
            verify_pool_witness(target, chain, check, changed)
        changed = copy.deepcopy(records)
        changed[1], changed[2] = changed[2], changed[1]
        with self.assertRaisesRegex(RuntimeError, 'PUBLIC_WINDOW_POOL_WITNESS_REQUEST'):
            verify_pool_witness(target, chain, check, changed)
        changed = copy.deepcopy(records)
        response = json.loads(changed[-2]['response'])
        response['result'] = '0x' + ''.join(f'{word:064x}' for word in (18, 23, 0))
        changed[-2]['response'] = json.dumps(response)
        changed[-2]['response_sha256'] = sha(changed[-2]['response'].encode())
        with self.assertRaisesRegex(ValueError, 'PUBLIC_WINDOW_POOL_WITNESS_PROJECTION'):
            verify_pool_witness(target, chain, check, changed)

    def test_replay_retained_window_never_starts_an_owner_or_checks_upstream(self):
        target = json.loads((ROOT / 'integration/config/chain-targets.json').read_text())['targets']['bsc']
        old_config, chain = config_for(target, ['https://one.example', 'https://two.example'])
        configured, = chain['pools']
        snapshots = [snapshot(block(height), seq) for seq, height in enumerate(range(10, 14), 1)]
        for snap in snapshots:
            snap['pools'][0] = dict(pool_id=configured['id'], chain_key=chain['key'], reserve0='17', reserve1='23',
                                    **{key: configured[key] for key in ('protocol', 'token0', 'token1')})
        first, last = snapshots[0], snapshots[-1]
        records = [dict(reference=snap['reference'], pools=snap['pools'], payload_hash='a' * 64,
                        kind='ONLINE_BASELINE_COMMIT' if seq == 1 else 'BLOCK_COMMIT', record_id=f'evm:56/1/{seq}')
                   for seq, snap in enumerate(snapshots, 1)]
        checks = [dict(block=snap['reference']['block'], pool=configured['id'],
                       contract_state=dict(reserve0='17', reserve1='23')) for snap in (first, last)]
        online = dict(first=first, last=last, records=records, pool_checks=checks)
        old_config['state']['path'] = '/old/state'
        with tempfile.TemporaryDirectory() as tmp:
            retained = Path(tmp).resolve()
            (retained / 'config-dev.yaml').write_text(json.dumps(old_config))
            (retained / 'online-window.json').write_text(json.dumps(online))
            (retained / 'offline-config.yaml').write_text('existing replay output')
            output = StringIO()
            with patch('public_evm_window.capture') as collect, patch('public_evm_window.check_snapshot') as check, \
                    patch('public_evm_window.replay', return_value={}) as replay, redirect_stdout(output):
                self.assertEqual(main(['--replay-directory', tmp]), 0)
                collect.assert_not_called()
                check.assert_not_called()
                _, workspace, config, chain, *window = replay.call_args.args
                self.assertNotEqual(workspace, retained)
                self.assertEqual(config['state']['path'], str(retained / 'state'))
                self.assertEqual(chain, old_config['chains'][0])
                self.assertEqual(window, [first, last, records])
                self.assertEqual(json.loads(output.getvalue())['pool_checks'], checks)
                self.assertEqual(json.loads(output.getvalue())['poll_interval_ms'], 2000)
                self.assertEqual(json.loads(output.getvalue())['raw_evidence_max_bytes'], 512 << 20)
                self.assertEqual((retained / 'offline-config.yaml').read_text(), 'existing replay output')
                checks[1]['block'] = checks[0]['block']
                (retained / 'online-window.json').write_text(json.dumps(online))
                with redirect_stderr(StringIO()) as errors:
                    self.assertEqual(main(['--replay-directory', tmp]), 1)
                self.assertIn('PUBLIC_WINDOW_RETAINED_WITNESS', errors.getvalue())
                checks[1]['block'] = last['reference']['block']
                checks[1]['contract_state']['reserve0'] = '18'
                (retained / 'online-window.json').write_text(json.dumps(online))
                with redirect_stderr(StringIO()) as errors:
                    self.assertEqual(main(['--replay-directory', tmp]), 1)
                self.assertIn('PUBLIC_WINDOW_RETAINED_WITNESS', errors.getvalue())
                checks[1]['contract_state']['reserve0'] = '17'
                online['finalized_ancestry_head'] = 'a' * 64
                (retained / 'online-window.json').write_text(json.dumps(online))
                modified = copy.deepcopy(old_config)
                modified['chains'][0]['pools'][0]['v2']['expected_code_sha256'] = 'b' * 64
                (retained / 'config-dev.yaml').write_text(json.dumps(modified))
                with redirect_stderr(StringIO()) as errors:
                    self.assertEqual(main(['--replay-directory', tmp]), 1)
                self.assertIn('PUBLIC_WINDOW_RETAINED_POOL_SCOPE', errors.getvalue())
                replay.assert_called_once()
                (retained / 'config-dev.yaml').write_text(json.dumps(old_config))
                self.assertEqual(main(['--replay-directory', tmp]), 0)
                self.assertEqual(replay.call_args.kwargs['ancestry'], (retained / 'finalized-ancestry.ndjson', 'a' * 64))

    def test_capture_order_retains_nanoseconds_and_requires_utc(self):
        prefix = '2026-11-23T05:00:00'
        times = [capture_time_key(prefix + suffix) for suffix in ('Z', '.000000001Z', '.000000002Z', '.1Z')]
        self.assertTrue(all(a < b for a, b in zip(times, times[1:])))
        self.assertEqual(capture_time_key(prefix + '.100000000Z'), times[-1])
        with self.assertRaisesRegex(ValueError, 'PUBLIC_WINDOW_CAPTURE_TIME'):
            capture_time_key(prefix + '.0000000001Z')

    def test_bsc_state_check_can_use_distinct_fallback_without_primary(self):
        primary, secondary = 'https://one.example', 'https://two.example'
        chain = dict(key='evm:56', rpc_urls=[primary, secondary])
        self.assertEqual(state_witness(chain)['rpc_urls'], [BSC_SWAP_WITNESS, BSC_STATE_WITNESS, secondary])
        self.assertEqual(state_witness(dict(chain, rpc_urls=[BSC_STATE_WITNESS, secondary]))['rpc_urls'],
                         [BSC_SWAP_WITNESS, secondary])
        self.assertEqual(state_witness(dict(chain, rpc_urls=[primary, BSC_STATE_WITNESS]))['rpc_urls'],
                         [BSC_SWAP_WITNESS, BSC_STATE_WITNESS])
        self.assertEqual(state_witness(dict(chain, key='evm:137'))['rpc_urls'], [secondary])

    def test_v3_witness_limits_preserve_the_owner_configuration(self):
        primary, secondary = 'https://one.example', 'https://two.example'
        for key, url, batch in (('evm:10', OP_STATE_WITNESS, 4), ('evm:8453', BASE_STATE_WITNESS, 1)):
            with self.subTest(chain=key):
                chain = dict(key=key, rpc_urls=[primary, secondary], pools=[dict(v3=dict(tick_read_batch_size=8))])
                scope = state_witness(chain)
                self.assertEqual(scope['rpc_urls'], [secondary, url])
                self.assertEqual(scope['pools'][0]['v3']['tick_read_batch_size'], batch)
                self.assertEqual(chain['pools'][0]['v3']['tick_read_batch_size'], 8)
                self.assertEqual(state_witness(dict(chain, rpc_urls=[url, secondary]))['rpc_urls'], [secondary])
        chain = dict(key='evm:42161', rpc_urls=[primary, secondary], pools=[dict(v3=dict(tick_read_batch_size=4))])
        scope = state_witness(chain)
        self.assertEqual(scope['rpc_urls'], [secondary])
        self.assertEqual(scope['pools'][0]['v3']['multicall_witness'], chain['key'])
        self.assertNotIn('multicall_witness', chain['pools'][0]['v3'])

    def write_header(self, directory, ref, url, *, tag=None, captured_at='2026-11-23T05:00:00.1Z',
                     empty=False, **fields):
        height = ref['number_or_slot']
        header = dict(number=hex(height), hash=ref['hash'], parentHash=ref['parent_hash'],
                      timestamp=hex(ref['timestamp_ms'] // 1000), **fields)
        params = [tag or hex(height), False]
        reply = encoded(dict(jsonrpc='2.0', id=1, result=header))
        path = self.write_rpc(directory, ref['chain_key'], url, 'eth_getBlockByNumber', params, reply,
                              captured_at=captured_at, empty=empty)
        return path, params, reply

    def write_rpc(self, directory, chain, url, method, params, reply,
                  *, captured_at='2026-11-23T05:00:00.1Z', empty=False, http_status=None):
        observation = dict(source_kind='raw-json-rpc-response', method=method, params=params,
                           response=None if empty else base64.b64encode(reply).decode())
        if http_status is not None:
            observation['http_status'] = http_status
        raw = encoded(observation)
        owner = dict(Chain=chain, Height=0, Hash=sha(raw), ProviderID=provider_id(url))
        identifier = sha(encoded(owner))
        sealed = dict(Ref=dict(ID=identifier, Digest=sha(raw), Owner=owner, Bytes=len(raw)),
                      Data=base64.b64encode(raw).decode(), CapturedAt=captured_at)
        path = directory / f'{identifier}.raw'
        path.write_bytes(encoded(dict(Digest=sha(encoded(sealed)), Payload=sealed)))
        return path

    def test_numbered_replay_reroutes_only_sealed_hash_pinned_state_reads(self):
        chain = 'evm:1'
        primary_url, secondary_url = 'https://one.example', 'https://two.example'
        primary = NumberedArchiveRPC(provider_id(primary_url), chain)
        secondary = NumberedArchiveRPC(provider_id(secondary_url), chain)
        primary.state_peer, secondary.state_peer = secondary, primary
        params = ['0x' + 'a' * 40, dict(blockHash=block(12, chain)['hash'], requireCanonical=True)]
        call = [dict(to='0x' + 'b' * 40, data='0x252dba42'), params[1]]
        reply = encoded(dict(jsonrpc='2.0', id=1, result='0x01'))
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            for method, arguments in [('eth_getCode', params), ('eth_call', call), ('eth_getTransactionReceipt', params),
                                      ('eth_getCode', [params[0], '0xc'])]:
                path = self.write_rpc(directory, chain, secondary_url, method, arguments, reply)
                secondary.add(path, method, arguments, reply)
            self.assertEqual(primary.response('eth_getCode', params), reply)
            self.assertEqual(primary.response('eth_call', call), reply)
            self.assertEqual((primary.served, secondary.served, primary.rerouted_state_requests), (0, 2, 2))
            for method, arguments in [('eth_getTransactionReceipt', params), ('eth_getCode', [params[0], '0xc']),
                                      ('eth_getCode', [params[0], dict(params[1], requireCanonical=False)])]:
                with self.assertRaisesRegex(ValueError, 'UNRECORDED_RPC_REQUEST'):
                    primary.response(method, arguments)
            local = self.write_rpc(directory, chain, primary_url, 'eth_getCode', params, reply)
            primary.add(local, 'eth_getCode', params, reply)
            self.assertEqual(primary.response('eth_getCode', params), reply)
            self.assertEqual((primary.served, secondary.served, primary.rerouted_state_requests), (1, 2, 2))

    def test_bsc_numbered_replay_tolerates_only_reported_size_changes(self):
        chain, url, method, params = 'evm:56', 'https://one.example', 'eth_getBlockByNumber', ['0xc', True]
        archive = NumberedArchiveRPC(provider_id(url), chain)
        result = dict(hash=block(12)['hash'], size='0x123', transactions=[])
        with tempfile.TemporaryDirectory() as tmp:
            for variant in (result, dict(result, size='0x124')):
                body = encoded(dict(jsonrpc='2.0', id=1, result=variant))
                path = self.write_rpc(Path(tmp), chain, url, method, params, body)
                archive.add(path, method, params, body)
            self.assertEqual(archive.response(method, params), encoded(dict(jsonrpc='2.0', id=1, result=result)))
            conflict = encoded(dict(jsonrpc='2.0', id=1, result=dict(result, transactions=[{}])))
            path = self.write_rpc(Path(tmp), chain, url, method, params, conflict)
            with self.assertRaisesRegex(ValueError, 'AMBIGUOUS_CAPTURE_RESULT'):
                archive.add(path, method, params, conflict)

    def test_replayed_http_status_matches_the_sealed_response(self):
        chain, url, method, params = 'evm:56', 'https://one.example', 'eth_getBlockByNumber', ['0xc', False]
        archive = NumberedArchiveRPC(provider_id(url), chain)
        body = encoded(dict(jsonrpc='2.0', id=1, result={'hash': block(12)['hash']}))
        with tempfile.TemporaryDirectory() as tmp:
            path = self.write_rpc(Path(tmp), chain, url, method, params, body, http_status=429)
            archive.add(path, method, params, body, 429)
            request = urllib.request.Request(archive.start(), encoded(dict(jsonrpc='2.0', id=1, method=method, params=params)))
            try:
                with self.assertRaises(urllib.error.HTTPError) as raised:
                    urllib.request.urlopen(request, timeout=3)
                with raised.exception as reply:
                    self.assertEqual((reply.code, reply.read()), (429, body))
            finally:
                archive.close()
            self.assertFalse(archive.index)
            self.assertEqual(archive.served, 1)

    def test_moving_heads_are_exact_sealed_observations_and_never_served(self):
        first, last = block(10), block(13)
        urls = ['https://one.example', 'https://two.example']
        chain = dict(key='evm:56', rpc_urls=urls, native_proof=dict(max_lookahead=8))
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            self.write_header(directory, first, urls[0], tag='finalized', captured_at='2026-11-23T05:00:00.2Z')
            self.write_header(directory, first, urls[1], tag='finalized')
            self.write_header(directory, last, urls[1], tag='finalized', empty=True)
            path, params, reply = self.write_header(directory, last, urls[0], tag='finalized')
            archive = FinalizedObservations(directory, chain, dict(max_records=4, max_bytes=10000))
            archive.scan()
            archive.scan()
            self.assertEqual(len(archive.files), 4)
            self.assertEqual(archive.find(snapshot(first, 1))[0]['provider_id'], provider_id(urls[1]))
            self.assertEqual(archive.find(snapshot(last, 4))[0]['response_sha256'], sha(reply))
            self.assertIsNone(archive.find(snapshot(dict(last, parent_hash=last['hash']), 4)))
            source = NumberedArchiveRPC(provider_id(urls[0]), chain['key'])
            source.add(path, 'eth_getBlockByNumber', params, reply)
            with self.assertRaisesRegex(ValueError, 'UNRECORDED_RPC_REQUEST'):
                source.dispatch(dict(jsonrpc='2.0', id=1, method='eth_getBlockByNumber', params=params))

    def test_avalanche_binding_requires_all_same_provider_ancestors(self):
        key = 'evm:43114'
        head = block(13, key)
        target = snapshot(block(10, key), 1)
        urls = ['https://one.example', 'https://two.example']
        chain = dict(key=key, rpc_urls=urls, native_proof=dict(max_lookahead=8))
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            self.write_header(directory, head, urls[0], tag='finalized', settledHeight='0xa')
            self.write_header(directory, block(12, key), urls[0])
            self.write_header(directory, block(11, key), urls[1])
            self.write_header(directory, block(10, key), urls[0])
            archive = FinalizedObservations(directory, chain, dict(max_records=5, max_bytes=10000))
            archive.scan()
            self.assertIsNone(archive.find(target))
            self.write_header(directory, block(11, key), urls[0])
            archive.scan()
            observations = archive.find(target)
            self.assertEqual([row['block']['number_or_slot'] for row in observations], [13, 12, 11, 10])

    def test_journal_and_replay_reject_changed_pools_lineage_and_facts(self):
        snapshots = [snapshot(block(height), num) for num, height in enumerate(range(10, 13), 1)]
        first, _, last = snapshots
        records = [dict(reference=snap['reference'], pools=snap['pools'], payload_hash='a' * 64,
                        kind='ONLINE_BASELINE_COMMIT' if seq == 1 else 'BLOCK_COMMIT', record_id=f'evm:56/1/{seq}')
                   for seq, snap in enumerate(snapshots, 1)]
        verify_journal(first, last, records, 2)
        for field, value in [('parent_hash', first['reference']['block']['hash']), ('number_or_slot', 15)]:
            broken = copy.deepcopy(records)
            broken[-1]['reference']['block'][field] = value
            with self.assertRaisesRegex(ValueError, 'JOURNAL_DISCONTINUITY'):
                verify_journal(first, last, broken, 2)
        partial = copy.deepcopy(last)
        partial['pools'][0]['reserve0'] = '0'
        with self.assertRaisesRegex(ValueError, 'FINAL_SNAPSHOT'):
            verify_journal(first, partial, records, 2)
        rows = [dict(reference=record['reference'], block=record['reference']['block'], kind=record['kind'],
                     record_id=record['record_id'], payload_hash=record['payload_hash'],
                     staged_sha256='b' * 64, swap_count=1) for record in records[1:]]
        staged = {(row['block']['number_or_slot'], row['block']['hash']): row['staged_sha256'] for row in rows}
        decoded = dict(initial_snapshot=first, final_snapshot=last, initial_record=records[0], rows=rows)
        self.assertEqual(verify_replay(decoded, first, last, records, staged), rows)
        changed_baseline = dict(decoded, initial_record=dict(records[0], payload_hash='0' * 64))
        with self.assertRaisesRegex(ValueError, 'REPLAY_BASELINE_RECORD'):
            verify_replay(changed_baseline, first, last, records, staged)
        for field, value, reason in [('payload_hash', '0' * 64, 'REPLAY_JOURNAL'),
                                     ('record_id', 'evm:56/2/3', 'REPLAY_JOURNAL'),
                                     ('normalized_facts', {'blocks': []}, 'REPLAY_FACT_BATCH'),
                                     ('staged_sha256', '0' * 64, 'REPLAY_STAGED_FACTS')]:
            with self.subTest(field=field):
                broken = copy.deepcopy(decoded)
                broken['rows'][-1][field] = value
                with self.assertRaisesRegex(ValueError, reason):
                    verify_replay(broken, first, last, records, staged)

    def test_capture_checks_initial_pool_before_awaiting_a_tail(self):
        first, middle, last = [snapshot(block(n), seq) for seq, n in enumerate(range(10, 13), 1)]
        chain = dict(key='evm:56', rpc_urls=['https://one.example', 'https://two.example'],
                     native_proof=dict(max_lookahead=8))
        config = dict(chains=[chain], state=dict(path='/private/state'), journal=dict(raw_evidence={}),
                      startup=dict(max_tail_blocks=8, max_baseline_age_ms=1000))
        records = [dict(reference=snap['reference'], pools=snap['pools'], payload_hash='a' * 64,
                        kind='ONLINE_BASELINE_COMMIT' if seq == 1 else 'BLOCK_COMMIT', record_id=f'evm:56/1/{seq}')
                   for seq, snap in enumerate((first, middle, last), 1)]
        events = []
        samples = iter((first, last))

        def read(path):
            if path.endswith('/baseline'):
                snap = next(samples)
                events.append(('sample', snap['reference']['journal_seq']))
                return snap
            return records

        @contextmanager
        def owner(*_):
            process = Mock()
            process.poll.return_value = None
            yield process, read, BytesIO(b'old-event\n' + b' ' * 2048 + b'latest-parser-error\n')

        def check(_target, _chain, snap, _age, *, verify_v3_ticks):
            self.assertTrue(verify_v3_ticks)
            self.assertEqual(_chain['rpc_urls'], [BSC_SWAP_WITNESS, BSC_STATE_WITNESS, chain['rpc_urls'][1]])
            events.append(('check', snap['reference']['journal_seq']))
            return {'verified': True}

        with patch('public_evm_window.owner_process', owner), patch('public_evm_window.check_snapshot', check), \
                patch.object(FinalizedObservations, 'scan'), patch.object(FinalizedObservations, 'find', return_value=[True]), \
                patch('public_evm_window.time.sleep'):
            self.assertEqual(capture(Path('parser'), config, {}, Path('/private'), 2, 30),
                             (first, last, records, {'verified': True}, None, None))
            self.assertEqual(events, [('sample', 1), ('check', 1), ('sample', 3)])

            replaced = copy.deepcopy(last)
            replaced['reference']['online_generation'] = 2
            samples = iter((first, replaced))
            with self.assertRaisesRegex(ValueError, 'PUBLIC_WINDOW_JOURNAL_DISCONTINUITY') as raised:
                capture(Path('parser'), config, {}, Path('/private'), 2, 30)
            message = str(raised.exception)
            self.assertIn('start_height=10 start_generation=1 height=12 generation=2', message)
            self.assertIn('latest-parser-error', message)
            self.assertNotIn('old-event', message)

            newer = snapshot(block(13), 4)
            records.append(dict(reference=newer['reference'], pools=newer['pools'], payload_hash='a'*64,
                                kind='BLOCK_COMMIT', record_id='evm:56/1/4'))
            samples = iter((first, newer))

            def scan(archive):
                archive.finalized[12] = []

            def witnessed(_archive, snap):
                return [True] if snap in (first, last) else None

            with patch.object(FinalizedObservations, 'scan', new=scan), \
                    patch.object(FinalizedObservations, 'find', new=witnessed):
                self.assertEqual(capture(Path('parser'), config, {}, Path('/private'), 2, 30),
                                 (first, last, records[:3], {'verified': True}, None, None))

            samples = iter((first, newer))
            successor = dict(block=block(16), provider_id=provider_id(chain['rpc_urls'][0]),
                             record_sha256='d' * 64, captured_at='2026-11-29T00:00:00Z')

            def scan_successor(archive):
                archive.finalized[16] = [successor]

            def witnessed_baseline(_archive, snap):
                return [True] if snap == first else None

            with patch.object(FinalizedObservations, 'scan', new=scan_successor), \
                    patch.object(FinalizedObservations, 'find', new=witnessed_baseline):
                self.assertEqual(capture(Path('parser'), config, {}, Path('/private'), 2, 30),
                                 (first, newer, records, {'verified': True}, successor, None))

    def test_capture_timeout_reports_committed_progress_and_finalized_target(self):
        first, partial = snapshot(block(10), 1), snapshot(block(14), 5)
        config = dict(chains=[dict(key='evm:56', rpc_urls=['https://one.example', 'https://two.example'],
                                   native_proof=dict(max_lookahead=8))],
                      state=dict(path='/private/state'), journal=dict(raw_evidence={}),
                      startup=dict(max_tail_blocks=64, max_baseline_age_ms=1000))

        @contextmanager
        def owner(*_):
            process = Mock()
            process.poll.return_value = None
            read = Mock(side_effect=[first, partial])
            yield process, read, BytesIO(b'parser-log\n')

        def scan(heads):
            heads.finalized[24] = []

        with patch('public_evm_window.owner_process', owner), patch('public_evm_window.check_snapshot'), \
                patch.object(FinalizedObservations, 'scan', new=scan), \
                patch.object(FinalizedObservations, 'find', side_effect=[[True], None]), \
                patch('public_evm_window.time.monotonic', side_effect=[0, 1, 1, 2, 32]), \
                patch('public_evm_window.time.sleep'):
            with self.assertRaisesRegex(RuntimeError, 'continuous journal incomplete') as raised:
                capture(Path('parser'), config, {}, Path('/private'), 8, 30)
        self.assertIn('start_height=10 height=14 generation=1 commits=4 minimum_commits=8', str(raised.exception))
        self.assertIn('highest_finalized_height=24 current_finalized_witness=False', str(raised.exception))

    def test_v2_swap_witness_compares_all_event_amounts_and_rejects_foreign_logs(self):
        for chain, protocol, endpoint, decoder in (
            ('evm:56', 'pancake-v2', BSC_SWAP_WITNESS, 'evm-v2-swap/2'),
            ('evm:1', 'uniswap-v2-complete', ETHEREUM_SWAP_WITNESS, 'ethereum-uniswap-v2-swap/1'),
        ):
            with self.subTest(chain=chain):
                self.check_v2_swap_witness(chain, protocol, endpoint, decoder)

    def check_v2_swap_witness(self, chain, protocol, endpoint, decoder):
        pool, token0, token1 = ('0x' + value * 40 for value in ('a', 'b', 'c'))
        probe = dict(pool=pool, token0=token0, token1=token1, protocol=protocol)
        target = dict(chain_key=chain, public_pool_probe=probe)
        first, traded, last = (block(h, chain) for h in range(10, 13))
        swap = dict(event_id=f"{chain}/{traded['hash']}/2/3", tx_hash='0x' + 'e' * 64,
                    tx_index=2, log_index=3, pool_id=pool, token0=token0, token1=token1,
                    amount0_in=str(2**128), amount1_in='0', amount0_out='0', amount1_out='17')
        records = [dict(reference=dict(block=first))]
        for ref, swaps in ((traded, [swap]), (last, [])):
            records.append(dict(reference=dict(block=ref), normalized_facts=dict(
                schema_version=1, decoder_version=decoder, blocks=[dict(block=ref, swaps=swaps)])))
        reply = dict(address=pool, removed=False, topics=[V2_SWAP_TOPIC, '0x' + '0' * 64, '0x' + '0' * 64],
                     transactionHash=swap['tx_hash'], blockHash=traded['hash'], blockNumber='0xb',
                     transactionIndex='0x2', logIndex='0x3',
                     data='0x' + ''.join(f'{value:064x}' for value in (2**128, 0, 0, 17)))
        replies = [reply]

        def read_witness(url, method, params):
            self.assertEqual(url, endpoint)
            if method == 'eth_getLogs':
                self.assertEqual(params, [dict(address=pool, topics=[V2_SWAP_TOPIC], fromBlock='0xb', toBlock='0xc')])
                return replies
            if method == 'eth_chainId':
                return hex(int(chain.split(':')[1]))
            self.assertEqual(method, 'eth_getBlockByNumber')
            ref = block(int(params[0], 16), chain)
            return dict(number=params[0], hash=ref['hash'], parentHash=ref['parent_hash'],
                        timestamp=hex(ref['timestamp_ms']//1000))

        with patch('public_evm_window.rpc', side_effect=read_witness):
            observed, observations = witness_swaps(target, records)
            observations = copy.deepcopy(observations)
            self.assertEqual((observed['count'], observed['first_swap']), (1, swap))
            replies[:] = [dict(reply, blockHash=last['hash'])]
            with self.assertRaisesRegex(ValueError, 'WITNESS_LOG_IDENTITY'):
                witness_swaps(target, records)
            replies[:] = [reply, reply]
            with self.assertRaisesRegex(ValueError, 'WITNESS_LOG_IDENTITY'):
                witness_swaps(target, records)
            replies[:] = [reply]
            broken = copy.deepcopy(records)
            broken[1]['normalized_facts']['blocks'][0]['swaps'][0]['amount1_out'] = '18'
            with self.assertRaisesRegex(ValueError, 'WITNESS_FACTS'):
                witness_swaps(target, broken)
            broken = copy.deepcopy(records)
            broken[1]['normalized_facts']['decoder_version'] = 'uniswap-v2/1'
            with self.assertRaisesRegex(ValueError, 'WITNESS_FACTS'):
                witness_swaps(target, broken)

        online = dict(first=records[0], last=records[-1], records=records, pool_checks=[],
                      swap_witness=observed, swap_witness_observations=observations)
        config = dict(startup=dict(max_baseline_age_ms=60000, max_tail_blocks=8),
                      journal=dict(poll_interval_ms=2000, raw_evidence=dict(max_bytes=1024)))
        owner_chain = dict(key=chain, pools=[dict(id=pool, token0=token0, token1=token1, protocol=protocol)])
        with (patch('public_evm_window.replay', return_value=dict(history={'passed': True})) as replay,
              patch('public_evm_window.rpc', side_effect=AssertionError('unexpected network read'))):
            result = replay_report(Path('replay'), Path('/private'), config, owner_chain, online)
            self.assertEqual(result['swap_witness'], observed)
            legacy = {key: value for key, value in online.items() if key != 'swap_witness_observations'}
            legacy['swap_witness'] = {key: value for key, value in observed.items() if key != 'observations_sha256'}
            self.assertEqual(replay_report(Path('replay'), Path('/private'), config, owner_chain, legacy)[
                'swap_witness'], legacy['swap_witness'])
            replay.reset_mock()
            with self.assertRaisesRegex(ValueError, 'PUBLIC_WINDOW_RETAINED_SWAP_WITNESS'):
                replay_report(Path('replay'), Path('/private'), config, owner_chain, dict(legacy, swap_witness=observed))
            tampered = copy.deepcopy(online)
            tampered['swap_witness_observations']['logs'][0]['data'] = reply['data'][:-2] + '12'
            with self.assertRaisesRegex(ValueError, 'WITNESS_FACTS'):
                replay_report(Path('replay'), Path('/private'), config, owner_chain, tampered)
            tampered = copy.deepcopy(online)
            tampered['swap_witness_observations']['last_block']['hash'] = first['hash']
            with self.assertRaisesRegex(ValueError, 'WITNESS_BLOCK'):
                replay_report(Path('replay'), Path('/private'), config, owner_chain, tampered)
            online['swap_witness'] = dict(observed, swaps_sha256='0' * 64)
            with self.assertRaisesRegex(ValueError, 'PUBLIC_WINDOW_RETAINED_SWAP_WITNESS'):
                replay_report(Path('replay'), Path('/private'), config, owner_chain, online)
            replay.assert_not_called()

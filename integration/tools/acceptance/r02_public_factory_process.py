#!/usr/bin/env python3
"""Follow a fixed public factory event through the normal Go owner."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, nullcontext
from dataclasses import dataclass, replace
import gzip
import hashlib
import io
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import secrets
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request

import base_fixed_prefix
from configuration import ROOT, config_for, rpc_operator_digest, save_config, service_command
from current_v2_evidence import canonical, pairs as unique_json_pairs, provider_id
from public_evm_window import V3_QUOTERS, fact_decoder_base
from public_rpc_smoke import abi_words, pool_amount_out, rpc, rpc_reply, volatile_minimum_input
from r01_public_catalog import require
from r01_public_catalog_evm_process import free_port, read_http


@dataclass(frozen=True)
class FactoryCase:
    chain: str
    genesis: str
    sources: tuple[str, ...]
    creation_height: int
    creation_hash: str
    probe_height: int
    probe_hash: str
    quote_height: int
    quote_hash: str
    factory: dict
    static_pool: dict
    new_pool: str
    base_token: str
    new_token: str
    forward_amount: str | None
    reverse_amount: str | None
    sell_amount: str = '1000000000000000'
    admitted_pool_count: int = 1
    receipts_mode: str = 'bulk-auto'
    settlement_heads: tuple[int, int] | None = None
    cross_dex_sell_amount: int | None = None
    expect_empty: bool = False
    lfj_quote_inputs: tuple[int, int] | None = None
    prefetch_bulk_receipts: tuple[bool, ...] = ()
    quote_successors: tuple[str, ...] = ()
    expected_slipstream_swaps: tuple[tuple[int, dict], ...] = ()
    prior_sources: tuple[str, ...] = ()


ETH_FACTORY = '0x5c69bee701ef814a2b6a3edd4b1652cb9cc5aa6f'
UNISWAP_V2_PAIR_CODE = '8b5db55fa9ab3b9527508d4abe0b39eb588bf310270c8e04b3f38214e8ba63b4'
ETH_WETH = '0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2'
ETH_CREATION = '0x04862a175c97cf287915662452bacdc65635853bceaeb9099ba07038db712ea3'
BASE_FACTORY = '0x33128a8fc17869897dce68ed026d694621f6fdfd'
SLIPSTREAM_FACTORY = '0x5e7bb104d84c7cb9b682aac2f3d509f5f406809a'
ARBITRUM_SUSHI_FACTORY = '0xc35dadb65012ec5796536bd9864ed8773abc74c4'
ARBITRUM_SUSHI_PAIR_SHA256 = 'fb1fb4a7cf5d2213b95749762d7ab5268880008d5d0bcf1583df2aae021ceed0'
SLIPSTREAM_CREATION = '0xd23d6e329b6eda9087d73d0d30c8abd427e4fe552b65bd9d1465eec47867ab92'
SLIPSTREAM_TOKEN = '0x2bb53d9b7758924a316f71a4585dd75498f84679'
SLIPSTREAM_ORIGIN = '0x1111111111111111111111111111111111111111'
OP_STACK_WETH = '0x4200000000000000000000000000000000000006'
UNISWAP_V3_FACTORY = '0x1f98431c8ad98523631ae4a59f267346ea31f984'
UNISWAP_V3_FACTORY_CODE = 'fd5e0ec0633afeb92b2f6b6cac36e13a9732bd1914f8158a78f127d51d54a572'
ARBITRUM_WETH = '0x82af49447d8a07e3bd95bd0d56f35241523fbab1'
ARBITRUM_CREATION = '0x823605fdcc937f96263c7608943f2f7baf52c2546ff0585447d1bdcdb50f4e04'
AVALANCHE_FACTORY = '0x740b1c1de25031c31ff4fc9a62f554a55cdc1bad'
AVALANCHE_CREATION = '0xd4c8000698e4051df7b50773c5e5ea7012ea935fbe4a7ec6c44509bab2d5d60a'
LFJ_LIQUIDITY_BLOCK = 29155735
LFJ_LIQUIDITY_HASH = '0x280da44631e42c808643ce14a6e3fef90571dc942ea5531219aa0debfd8ad24a'
LFJ_STATE_METHODS = ('eth_call', 'eth_getCode', 'eth_getStorageAt')
LFJ_TREE_SOURCES = ('https://api.avax.network/ext/bc/C/rpc', 'https://avalanche-mainnet.gateway.tenderly.co')
LFJ_SETTLED_WINDOW = (
    (98608164, 98608172, '0xda8d0d6ffc7a3c56c02bbc5ccb6c28fbce53c673bc3dbb838052682d29bfde48'),
    (98608170, 98608173, '0xd6d4f660a8c205ddb2a2b66975997124edd1932b8fe2909897f7eb7cf3daad36'),
    (98608171, 98608174, '0x9cd0ab92770ae0fc04dcee000e3a88dad0559c22fa08155ebd2670aa2629f133'),
)
LFJ_POOL = dict(
    id='0xd446eb1660f766d533beceef890df7a69d26f7d1', protocol='lfj-lb-v21',
    token0='0xb31f66aa3c1e785363f0875a1b74e27b85fd66c7', token1='0xb97ef9ef8734c71904d8002f8b6bc66dd9c48a6e',
    fee_numerator=0, fee_denominator=10**18,
    lfj=dict(
        expected_code_sha256='ef6b43510eae22a8ae8f947b74c81fe5ce9700f8ccdf3aa279e8a41f0c49afbe',
        expected_implementation='0xee5a90098b270596ec35d637b30d908c862c86df',
        expected_implementation_code_sha256='4aee3bec3110018e4fcfb94dff0855577520c1a4d18a03ac5aeade434368d55c',
        expected_factory='0x8e42f2f4101563bf679975178e880fd87d3efd4e',
        expected_factory_code_sha256='229e8c0acf88aedd83d54f83ab3f88600a103dc82f00f4b7e6a4989379a023b6',
        expected_token0_code_sha256='cf07f3aad9dd1b07fe152671800a0e0aaf0ee5b6ff79f22e99a1bd2af30ddf7b',
        expected_token1_code_sha256='ccab4c280b0a8e99df4bf4e2e5032339dd13caf00a881dafaed08a91fef6041b',
        bin_step=20, token_policy='standard', max_bins=4096, max_steps=8192, parallel_bin_traversal=True,
    ),
)
AVALANCHE_USDT_USDC = dict(
    id='0x804226ca4edb38e7ef56d16d16e92dc3223347a0', protocol='uniswap-v3',
    token0='0x9702230a8ea53601f5cd2dc00fdbc13d4df4a8c7', token1=LFJ_POOL['token1'],
    fee_numerator=100, fee_denominator=1000000,
    v3=dict(
        expected_factory=AVALANCHE_FACTORY, tick_word_radius=0, max_initialized_ticks=128, max_steps=256,
        expected_code_sha256='5036bedd575ba1a1dcf52feb7bf803ccce33d7899d0686ede8b496278ac38795',
    ),
)
PANCAKE_V2_FACTORY = '0xca143ce32fe78f1f7019d7d551a6402fc5350c73'
PANCAKE_V2_PAIR_CODE = 'ab89a0244c7e5a86aa8e1673b4c5b825db93bc406c7934e923ebb0a7c4548ac7'
BSC_WBNB = '0xbb4cdb9cbd36b01bd1cbaebf2de08d9173bc095c'
BSC_CREATION = '0xf1a276829333bd8026130ccde99989114180e7783513082b9a6f2d00574b3017'
POLYGON_WPOL = '0x0d500b1d8e8ef31e21c99d1db9a6444d3adf1270'
POLYGON_CREATION = '0x8214cae35010833aeae4334ee8c7f6de2e94e04f8fee9f8e6d72f9294b80772b'
OPTIMISM_CREATION = '0x70165ec646831da19ba1d978e623614a87513f8eb4fb9fc218db8bc9c7e1adf3'
AERODROME_CREATION = '0xa8a7a8ee9753a39caee8ee229d56d03a32c8ce8ea3f97c84789546523420ec58'
VELODROME_CREATION = '0x725f61b92d15c0464b3accc8454b78cead0c0c940e46d70d83d7e3cab3e3f985'
AERODROME_IDENTITY = dict(
    expected_factory='0x420dd381b31aef6683db6b902084cb0ffece40da',
    expected_factory_code_sha256='103dcf0119df9222aef2686cc14b8377beb9593cd36d0c1f21bc823293044935',
    expected_code_sha256='286e41d55e4b2dfea60a0917e82134b7c2922c11a17bd93fa43943c26ef0f7a5',
    expected_implementation='0xa4e46b4f701c62e14df11b48dce76a7d793cd6d7',
    expected_implementation_code_sha256='20f608a4646c1646912f6051cf6622a6f4cad87bad987324d755f105799788df',
)
VELODROME_IDENTITY = dict(
    expected_factory='0xf1046053aa5682b4f9a81b5481394da16be5ff5a',
    expected_factory_code_sha256='c8271e0cebe020b6892186a40b8a948058aff8232f2f077a3e6528efaec2d292',
    expected_code_sha256='0d8ec699b570e458378e593547d814ae86037f5f895b09963c778325b8b607cc',
    expected_implementation='0x95885af5492195f0754be71ad1545fe81364e531',
    expected_implementation_code_sha256='da15bb43edf6258b3b5e6a1a2ff807736b79e213901e9b76bb4851d5fa6835b3',
)


def clone_factory(version, identity, provenance_id):
    return dict(address=identity['expected_factory'], version=version, provenance_id=provenance_id, since=0,
                factory_code_sha256=identity['expected_factory_code_sha256'],
                pool_code_sha256=identity['expected_code_sha256'],
                pool_implementation=identity['expected_implementation'],
                pool_implementation_code_sha256=identity['expected_implementation_code_sha256'])

CASES = {
    'ethereum': FactoryCase(
        chain='evm:1', genesis='0xd4e56740f876aef8c010b86a40d5f56745a118d0906a34e69aec8c0db1cb8fa3',
        sources=('https://ethereum-rpc.publicnode.com', 'https://eth.drpc.org'),
        creation_height=26514620, creation_hash=ETH_CREATION,
        probe_height=26514149, probe_hash='0xa87c1ec701ce3caf851477f98f1a1192aea5fc18ef6e56ad34a1e8902be94b80',
        quote_height=26514620, quote_hash=ETH_CREATION,
        factory=dict(address=ETH_FACTORY, version='uniswap-v2', provenance_id='uniswap-v2-ethereum-original',
                     factory_code_sha256='3abc53f12a9cb8ae37ebfada9efc261c1ab4c2759d161e341a49bf67df3f8321',
                     pool_code_sha256=UNISWAP_V2_PAIR_CODE, since=0),
        static_pool=dict(id='0xb4e16d0168e52d35cacd2c6185b44281ec28c9dc', protocol='uniswap-v2',
                         token0='0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48', token1=ETH_WETH, fee_numerator=3,
                         fee_denominator=1000,
                         v2=dict(expected_factory=ETH_FACTORY, expected_code_sha256=UNISWAP_V2_PAIR_CODE)),
        new_pool='0x92f84ee111ea999a88655f77843ba36534dfecca', base_token=ETH_WETH,
        new_token='0x2773102456a7ba64da984646ed3b0e871b84dcb8',
        forward_amount='446424573501097031298974611', reverse_amount='984211133872795',
    ),
    'base': FactoryCase(
        chain='evm:8453', genesis='0xf712aa9241cc24369b143cf6dce85f0902a9731e70d66818a3a5845b296c73dd',
        sources=('https://mainnet.base.org', 'https://base.gateway.tenderly.co'),
        creation_height=63467852, creation_hash='0xd6111bc3dbf54851e3e65bc9e7b963d537ebc13f98d22897ed09eb4c501c13e6',
        probe_height=63467851, probe_hash='0x12d1e9ad49bbdb0a07774f662666d5ce31312d4650dfb7c86b86beb376a1f809',
        quote_height=63467857, quote_hash='0xef874a5282de35e76e74fb401654bf6cada9cd9e251d5187e56af47eafe189ec',
        factory=dict(address=BASE_FACTORY, version='uniswap-v3', provenance_id='uniswap-v3-base-original',
                     factory_code_sha256='8545609892cc8d7d608dd4420ee110ab98448730570824fb029228e33846d28c',
                     since=1371680, max_initialized_ticks=128, max_steps=256,
                     pool_template=dict(profile='uniswap-v3-core-1.0.1-solc-0.7.6-800-istanbul')),
        static_pool=dict(id='0xcdac0d6c6c59727a65f871236188350531885c43', protocol='aerodrome-v2-volatile',
                         token0=OP_STACK_WETH, token1='0x833589fcd6edb6e08f4c7c32d4f71b54bda02913',
                         fee_numerator=30, fee_denominator=10000,
                         stable=dict(expected_factory='0x420dd381b31aef6683db6b902084cb0ffece40da',
                                     expected_code_sha256='286e41d55e4b2dfea60a0917e82134b7c2922c11a17bd93fa43943c26ef0f7a5',
                                     expected_factory_code_sha256='103dcf0119df9222aef2686cc14b8377beb9593cd36d0c1f21bc823293044935',
                                     expected_implementation='0xa4e46b4f701c62e14df11b48dce76a7d793cd6d7',
                                     expected_implementation_code_sha256='20f608a4646c1646912f6051cf6622a6f4cad87bad987324d755f105799788df')),
        new_pool='0x93777dc499bba92da3df070b3c7bc77a8f428421', base_token=OP_STACK_WETH,
        new_token='0x439a9c5de951155a62aa908c4263ea61bc96e430',
        # Direct QuoterV2 calls at the first Mint block, from both sources.
        forward_amount='19415571680721710139241', reverse_amount='942946040126919',
        cross_dex_sell_amount=10**6,
    ),
    'polygon': FactoryCase(
        chain='evm:137', genesis='0xa9c28ce2141b56c474f1dc504bee9b01eb1bd7d1a507580d5519d4437a97de1b',
        sources=('https://polygon.drpc.org', 'https://rpc-mainnet.matic.quiknode.pro'),
        creation_height=98088499, creation_hash=POLYGON_CREATION,
        probe_height=98088498, probe_hash='0x9a36624fc45e6d6716f5c7206c03ccd9262794e4ccf80d85b646e3c9c9232360',
        quote_height=98088499, quote_hash=POLYGON_CREATION,
        factory=dict(address=UNISWAP_V3_FACTORY, version='uniswap-v3', provenance_id='uniswap-v3-polygon-original',
                     factory_code_sha256=UNISWAP_V3_FACTORY_CODE,
                     since=22757547, max_initialized_ticks=128, max_steps=256,
                     pool_template=dict(profile='uniswap-v3-core-1.0.1-solc-0.7.6-800-istanbul')),
        static_pool=dict(id='0x1f0c5400a3c7e357cc7c9a3d2f7fe6ddf629d868', protocol='uniswap-v2',
                         token0=POLYGON_WPOL, token1='0x3c499c542cef5e3811e1192ce70d8cc03d5c3359',
                         fee_numerator=3, fee_denominator=1000,
                         v2=dict(expected_factory='0x9e5a52f57b3038f1b8eee45f28b3c1967e22799c',
                                 expected_code_sha256=UNISWAP_V2_PAIR_CODE)),
        new_pool='0x348aee207a4cab7600dc6a26f246ac079eb37eae', base_token=POLYGON_WPOL,
        new_token='0x8ab091321ab84855236cd3f0b13879ea8203a4a3',
        # Both RPC sources returned the same QuoterV2 amounts at the creation block.
        forward_amount='247377548113', reverse_amount='979135502567008',
        cross_dex_sell_amount=1000,
    ),
    'optimism': FactoryCase(
        chain='evm:10', genesis='0x7ca38a1916c42007829c55e69d3e9a73265554b586a499015373241b8a3fa48b',
        sources=('https://optimism.gateway.tenderly.co', 'https://optimism.drpc.org'),
        creation_height=160079821, creation_hash=OPTIMISM_CREATION,
        probe_height=160079820, probe_hash='0xa209e2761e24abe2cb4c711760b453ff6845a361e3e315ad1252271881485017',
        quote_height=160079821, quote_hash=OPTIMISM_CREATION,
        factory=dict(address=UNISWAP_V3_FACTORY, version='uniswap-v3', provenance_id='uniswap-v3-optimism-original',
                     factory_code_sha256=UNISWAP_V3_FACTORY_CODE,
                     since=0, max_initialized_ticks=128, max_steps=256,
                     pool_template=dict(profile='uniswap-v3-core-1.0.1-solc-0.7.6-800-istanbul')),
        static_pool=dict(id='0x4c43646304492a925e335f2b6d840c1489f17815', protocol='uniswap-v2',
                         token0='0x0b2c639c533813f4aa9d7837caf62653d097ff85', token1=OP_STACK_WETH,
                         fee_numerator=3, fee_denominator=1000,
                         v2=dict(expected_factory='0x0c3c1c532f1e39edf36be9fe0be1410313e074bf',
                                 expected_code_sha256=UNISWAP_V2_PAIR_CODE)),
        new_pool='0x19ad42fc33e7975bdde67005a6edfbe3a7e85595', base_token=OP_STACK_WETH,
        new_token='0x4b2772e1cf0a4a8c50a8de3dbc1abf8e1e6de5f3',
        # This input stays within the published tick word in both directions.
        forward_amount='6026307450442237', reverse_amount='966083527242', sell_amount='1000000000000',
    ),
    'arbitrum': FactoryCase(
        chain='evm:42161', genesis='0x7ee576b35482195fc49205cec9af72ce14f003b9ae69f6ba0faef4514be8b442',
        sources=('https://arbitrum-one.public.blastapi.io', 'https://docs-demo.arbitrum-mainnet.quiknode.pro'),
        creation_height=527279494, creation_hash=ARBITRUM_CREATION,
        probe_height=527279493, probe_hash='0x3fba68bf0bf2dd252f152ef62cf7708521e009b6f4e18646337c9caccf59ba17',
        quote_height=527279494, quote_hash=ARBITRUM_CREATION,
        factory=dict(address=UNISWAP_V3_FACTORY, version='uniswap-v3', provenance_id='uniswap-v3-arbitrum-original',
                     factory_code_sha256=UNISWAP_V3_FACTORY_CODE, since=0, max_initialized_ticks=128, max_steps=256,
                     pool_template=dict(profile='uniswap-v3-core-1.0.1-solc-0.7.6-800-istanbul')),
        static_pool=dict(id='0x9a3e119c77ac79d64362e1c1cbbfbd435c69a7e1', protocol='uniswap-v3',
                         token0=ARBITRUM_WETH, token1='0xabc974fce4d3108abd00288834f6b1aebf0b9562',
                         fee_numerator=3000, fee_denominator=1000000,
                         v3=dict(expected_factory=UNISWAP_V3_FACTORY, tick_word_radius=0,
                                 max_initialized_ticks=256, max_steps=8192,
                                 expected_code_sha256='874f7edea0961cf202dd39b4718f176b2e5ea0bcfe501856c25c3bf1ca4b02df')),
        new_pool='0x98eb23a08a168b977cea3e089795d3957f336163', base_token=ARBITRUM_WETH,
        new_token='0x29c18d20efbf6fc5db29cd382f82b3b34d9a7226',
        # BlastAPI and QuickNode agree on both QuoterV2 amounts at this block.
        sell_amount='1000000000000', forward_amount='75621359558992901', reverse_amount='910186316031',
        # BlastAPI exposes individual receipts and rejects eth_getBlockReceipts.
        receipts_mode='per-tx',
    ),
    'avalanche': FactoryCase(
        chain='evm:43114', genesis='0x31ced5b9beb7f8782b014660da0cb18cc409f121f408186886e1ca3e8eeca96b',
        sources=('https://api.avax.network/ext/bc/C/rpc',
                 'https://docs-demo.avalanche-mainnet.quiknode.pro/ext/bc/C/rpc'),
        creation_height=99588982, creation_hash=AVALANCHE_CREATION,
        probe_height=99588981, probe_hash='0x88f0425f2c9332d15180c0c35afee843a402a6782006c49298c6520edec330a3',
        quote_height=99588982, quote_hash=AVALANCHE_CREATION,
        factory=dict(address=AVALANCHE_FACTORY, version='uniswap-v3', provenance_id='uniswap-v3-avalanche-original',
                     factory_code_sha256='8e2e7189ed878d23159e2f650684b91220a4a69e433c59cf298653302b813b1b',
                     since=0, max_initialized_ticks=128, max_steps=256,
                     pool_template=dict(profile='uniswap-v3-core-1.0.1-solc-0.7.6-800-istanbul')),
        static_pool=dict(id='0x02312d3db9135b0a3ee43f791f594a433bc8f358', protocol='uniswap-v3',
                         token0='0xb97ef9ef8734c71904d8002f8b6bc66dd9c48a6e',
                         token1='0xc891eb4cbdeff6e073e859e987815ed1505c2acd',
                         fee_numerator=3000, fee_denominator=1000000,
                         v3=dict(expected_factory=AVALANCHE_FACTORY, tick_word_radius=0,
                                 max_initialized_ticks=128, max_steps=256,
                                 expected_code_sha256='8be9d48f4653f6db03e40e9f4207d78c51991ef4977389b142769b81a73ffafd')),
        new_pool='0x7d506d88edcd094e955a444a2c6470ccb3638b04',
        base_token='0x9702230a8ea53601f5cd2dc00fdbc13d4df4a8c7',
        new_token='0xc891eb4cbdeff6e073e859e987815ed1505c2acd',
        # Both RPC sources agree on the QuoterV2 amounts at the creation block.
        sell_amount='1000000', forward_amount='885545', reverse_amount='980085',
        receipts_mode='per-tx',
        settlement_heads=(99588989, 99588990),
    ),
    'bsc-single-source': FactoryCase(
        chain='evm:56', genesis='0x0d21840abff46b96c84b2ac9e10e4f5cdaeb5693cb665db62a2f3b02d2d57b5b',
        sources=('https://docs-demo.bsc.quiknode.pro',),
        creation_height=136279827, creation_hash=BSC_CREATION,
        probe_height=136279826, probe_hash='0x3e266a9a9a86e8e55288ce5c9f1256d4f4d10223ac17b99e6e094bf0df23c681',
        quote_height=136279827, quote_hash=BSC_CREATION,
        factory=dict(address=PANCAKE_V2_FACTORY, version='pancake-v2', provenance_id='pancake-v2-bsc-original',
                     factory_code_sha256='74aa65f879c1865d63680e869d990a43a151431b52836929dd0d166e4f056f7f',
                     pool_code_sha256=PANCAKE_V2_PAIR_CODE, since=0),
        static_pool=dict(id='0x16b9a82891338f9ba80e2d6970fdda79d1eb0dae', protocol='pancake-v2',
                         token0='0x55d398326f99059ff775485246999027b3197955', token1=BSC_WBNB,
                         fee_numerator=25, fee_denominator=10000,
                         v2=dict(expected_factory=PANCAKE_V2_FACTORY, expected_code_sha256=PANCAKE_V2_PAIR_CODE)),
        new_pool='0xf1b8690a3d1104ffe76180d9e8f5f46cf583067e', base_token=BSC_WBNB,
        new_token='0xfac54cf8f9da72016981f0421936911aa055b2be',
        # Pancake Router's getAmountsOut returns these amounts at the creation block.
        forward_amount='5941960578562351320696', reverse_amount='994950010450659',
        admitted_pool_count=2,
    ),
    'aerodrome-v2': FactoryCase(
        chain='evm:8453', genesis='0xf712aa9241cc24369b143cf6dce85f0902a9731e70d66818a3a5845b296c73dd',
        sources=('https://mainnet.base.org', 'https://base.gateway.tenderly.co'),
        creation_height=3647441, creation_hash=AERODROME_CREATION,
        probe_height=3647440, probe_hash='0x83154062f700c8bace0c710a3cbc63da021cb5db8ac3d3ab194cfaf8a1cc11ea',
        quote_height=3647441, quote_hash=AERODROME_CREATION,
        factory=clone_factory('aerodrome-v2', AERODROME_IDENTITY, 'aerodrome-v2-base-original'),
        static_pool=dict(id='0x723aef6543aece026a15662be4d3fb3424d502a9', protocol='aerodrome-v2-volatile',
                         token0='0x236aa50979d5f3de3bd1eeb40e81137f22ab794b',
                         token1='0xd9aaec86b65d86f6a7b5b1b0c42ffa531710b6ca',
                         fee_numerator=30, fee_denominator=10000, stable=AERODROME_IDENTITY),
        new_pool='0xcdac0d6c6c59727a65f871236188350531885c43', base_token=OP_STACK_WETH,
        new_token='0x833589fcd6edb6e08f4c7c32d4f71b54bda02913',
        forward_amount='322030', reverse_amount='4967539500312',
    ),
    'velodrome-v2': FactoryCase(
        chain='evm:10', genesis='0x7ca38a1916c42007829c55e69d3e9a73265554b586a499015373241b8a3fa48b',
        sources=('https://optimism.gateway.tenderly.co', 'https://mainnet.optimism.io'),
        receipts_mode='per-tx', prefetch_bulk_receipts=(True, False),
        creation_height=109523217, creation_hash=VELODROME_CREATION,
        probe_height=109523216, probe_hash='0xbfce20590b415697d9cc017571ddb094fbfaadb9b070c2b8788df72149b61406',
        quote_height=109523217, quote_hash=VELODROME_CREATION,
        factory=clone_factory('velodrome-v2', VELODROME_IDENTITY, 'velodrome-v2-optimism-original'),
        static_pool=dict(id='0x904f14f9ed81d0b0a40d8169b28592aac5687158', protocol='velodrome-v2-stable',
                         token0='0x46f21fda29f1339e0ab543763ff683d399e393ec',
                         token1='0x9560e827af36c94d2ac33a39bce1fe78631088db',
                         fee_numerator=100, fee_denominator=10000, stable=VELODROME_IDENTITY),
        new_pool='0xf4f2657ae744354baca871e56775e5083f7276ab', base_token=OP_STACK_WETH,
        new_token='0x0b2c639c533813f4aa9d7837caf62653d097ff85',
        forward_amount='1570924', reverse_amount='955943302144421',
    ),
}

CASES['optimism-velodrome-uniswap'] = replace(
    CASES['optimism'],
    sources=('https://optimism.gateway.tenderly.co', 'https://mainnet.optimism.io'),
    receipts_mode='per-tx',
    prefetch_bulk_receipts=(True, False),
    static_pool=dict(id=CASES['velodrome-v2'].new_pool, protocol='velodrome-v2-volatile',
                     token0=CASES['velodrome-v2'].new_token, token1=OP_STACK_WETH,
                     fee_numerator=30, fee_denominator=10000, stable=VELODROME_IDENTITY),
    cross_dex_sell_amount=1000,
)

CASES['optimism-velodrome-uniswap-follow'] = replace(
    CASES['optimism-velodrome-uniswap'],
    quote_successors=(
        '0x7798f65f2e4efbec2531566535f356b10f28e558c613b5db6ab1a307b008610a',
        '0x7bdca7900a31afc11cd75aa956dfa62b8bf3c924caa0ad19c9d063b3da7c0a49',
    ),
)

CASES['optimism-velodrome-stable-uniswap'] = replace(
    CASES['optimism-velodrome-uniswap-follow'],
    static_pool=dict(id='0xa3031d9fd5010496a2baf8afce27ef6f3849fb10', protocol='velodrome-v2-stable',
                     token0='0x1f32b1c2345538c0c6f582fcb022739c4a194ebb', token1=OP_STACK_WETH,
                     fee_numerator=5, fee_denominator=10000, stable=VELODROME_IDENTITY),
    cross_dex_sell_amount=10**12,
)

CASES['bsc-v3'] = replace(
    CASES['bsc-single-source'],
    creation_height=136279227, creation_hash='0x187e3e1cc649fed33246d4a9100cb26b0d5b179b369fec6d9fc2bbd38bebd1d0',
    probe_height=136279226, probe_hash='0xba1726ed1f1e94929973df87f618f31a9df25de49e93a75437d72fb84057ee15',
    quote_height=136279227, quote_hash='0x187e3e1cc649fed33246d4a9100cb26b0d5b179b369fec6d9fc2bbd38bebd1d0',
    factory=dict(address='0x0bfbcf9fa4f9c56b0f40a671ad40e0805a091865', version='pancake-v3',
                 provenance_id='pancake-v3-bsc-original', since=26956207,
                 factory_code_sha256='d897214b5c44a04cf1e9be8546eaa60afd4bf29ad9ab17c16db40fa6c2c89d00',
                 tick_word_radius=1, max_initialized_ticks=128, max_steps=256,
                 pool_template=dict(profile='pancake-v3-bsc-solc-0.7.6-400-istanbul')),
    new_pool='0x1a75c76c3eafdfa62fc7dc4e58121134e50e25d9',
    new_token='0xaecd070d8d280d73f38e7bd3a0ec69f9b7afa67a',
    forward_amount='10109165993732991900', reverse_amount='357556270319612',
    admitted_pool_count=1, cross_dex_sell_amount=10**18,
)

CASES['bsc-v3-recovery'] = replace(
    CASES['bsc-v3'],
    sources=('https://rpc.nodeflare.app/bnb/public', 'https://bnb-mainnet.g.alchemy.com/public'),
    receipts_mode='per-tx', prefetch_bulk_receipts=(True, False),
)

CASES['bsc-v3-follow'] = replace(
    CASES['bsc-v3-recovery'],
    quote_successors=(
        '0x65f3def56975b130c33653d9a1c46195ea8cf4696a45f979c1a92185bd2239f1',
        '0x94e291c10a87048c3f2a5b822798bfbecd898466aaf5b6a1b6e065565a9e8688',
        '0x9b9825efdbb61f89ddf8c5bea0416da074c593b8db3cbda56d9fc383a642acca',
        '0xe203b1b99a6e38fc391d187d11c87e7649a9342258d21c898e88c84a5d668bb5',
        '0xf39a4cff76792ea285a2baf992329609fc380a339477e8f9b166ed22a85d1e7b',
        '0xe94ef4fa648230fd8a845392fe4c88d247c2728719a92e0e14023eaac6d2930c',
        '0xa358b2bcf75b740e6925da740f1456db7e17ac5d06cd72d83c15bd96dd4a4e66',
        '0xb41fcd4209a98942475812d4f2234328adc97d50d33765414e1dc0f0e115f9f4',
        '0xac41e66ffbc9fe0139af24377ce2908916cd3603e7dc273cc88d703c8874ec8f',
    ),
)

CASES['avalanche-lfj-discovery'] = replace(
    CASES['avalanche'],
    sources=('https://avalanche-mainnet.gateway.tenderly.co', CASES['avalanche'].sources[1]),
    creation_height=33319980, creation_hash='0x2a0334beb5d43fea716c12ba8a391cd4ba8a40780dfb05a17f010ac64d5f29ec',
    probe_height=33319979, probe_hash='0x5525e434263eabaddaf8f7ad2e354ef77fb82ecafec92cd22cded7c5959b2bc3',
    quote_height=33319980, quote_hash='0x2a0334beb5d43fea716c12ba8a391cd4ba8a40780dfb05a17f010ac64d5f29ec',
    factory=dict(
        address=LFJ_POOL['lfj']['expected_factory'], version='lfj-lb-v21', provenance_id='lfj-v21-avalanche-3e30fdae',
        factory_code_sha256=LFJ_POOL['lfj']['expected_factory_code_sha256'],
        pool_implementation='0x3e30fdae04c08fc20fa2fe0cf55c95d99a9c2d8f',
        pool_implementation_code_sha256='1a2aedfcc079df9cf6a43e9754a0d51725b0e22503e4350c9251643df292aa68',
        since=33319980, max_steps=8192,
        lfj=dict(max_bins=4096, bin_read_multicall=True, token_code_sha256={
            '0x152b9d0fdc40c096757f570a51e494bd4b943e50': '04c21a87869e6bb763c7295c707de253b07065ff13d659aeff5df235b3c1147b',
            AVALANCHE_USDT_USDC['token0']: 'f493237b9d26fcb9d47fc3685d30e1e17c8302b5d84071394e77642cfa14cfcb',
        }),
    ),
    static_pool=AVALANCHE_USDT_USDC,
    new_pool='0x5ff7173aaa1eb7384eb44f467aba5eadd9c2b0bc',
    new_token='0x152b9d0fdc40c096757f570a51e494bd4b943e50',
    forward_amount=None, reverse_amount=None, sell_amount='1000000', settlement_heads=None, expect_empty=True,
)

CASES['ethereum-v3'] = replace(
    CASES['ethereum'],
    sources=('https://mainnet.gateway.tenderly.co', 'https://eth.drpc.org'),
    creation_height=26514149, creation_hash='0xa87c1ec701ce3caf851477f98f1a1192aea5fc18ef6e56ad34a1e8902be94b80',
    probe_height=26514148, probe_hash='0x0ab228d5aabef62e324ad47279ef39ee910f88b15ec51a4cba9f491ad1cee1d9',
    quote_height=26514149, quote_hash='0xa87c1ec701ce3caf851477f98f1a1192aea5fc18ef6e56ad34a1e8902be94b80',
    factory=dict(address=UNISWAP_V3_FACTORY, version='uniswap-v3', provenance_id='uniswap-v3-ethereum-original',
                 factory_code_sha256=UNISWAP_V3_FACTORY_CODE, since=0, max_initialized_ticks=128, max_steps=256,
                 pool_template=dict(profile='uniswap-v3-core-1.0.1-solc-0.7.6-800-istanbul')),
    new_pool='0x8ea98d30f1af4d5f5fdf27db81dee9a2bcebf76b',
    new_token='0xe34b4a94bc7b76aa296501d9061154d10e8a1d78',
    sell_amount='1000000000000', forward_amount='73039436558479258649', reverse_amount='999799470727',
    cross_dex_sell_amount=1000,
)

CASES['ethereum-v3-follow'] = replace(
    CASES['ethereum-v3'],
    receipts_mode='bulk-auto', prefetch_bulk_receipts=(True, True),
    quote_successors=(
        '0xa07980e0c0ac2e731b1cd3a190774f1cf5a832f04f1130193c6f2e95b6e620c6',
        '0xaee775b5a45288716a1fc3a846641d9c3cefbf2bd7992581bfb98ff16d179e7b',
    ),
)

CASES['arbitrum-sushi-v2'] = replace(
    CASES['arbitrum'],
    sources=('https://arbitrum.gateway.tenderly.co', 'https://arbitrum-one.public.blastapi.io'),
    static_pool=dict(id='0x57b85fef094e10b5eecdf350af688299e9553378', protocol='sushiswap-v2',
                     token0=ARBITRUM_WETH, token1='0xaf88d065e77c8cc2239327c5edb3a432268e5831',
                     fee_numerator=3, fee_denominator=1000,
                     v2=dict(expected_factory=ARBITRUM_SUSHI_FACTORY, expected_code_sha256=ARBITRUM_SUSHI_PAIR_SHA256)),
    cross_dex_sell_amount=1000,
)

CASES['arbitrum-sushi-v2-discovery'] = replace(
    CASES['arbitrum-sushi-v2'],
    creation_height=259305679, quote_height=259305679, probe_height=259305678,
    creation_hash='0x7514b0e9be98e731b3252c1cf84890eb576362d4f1f089980a0a1c0cea05d1c9',
    quote_hash='0x7514b0e9be98e731b3252c1cf84890eb576362d4f1f089980a0a1c0cea05d1c9',
    probe_hash='0x37128f08ece84ec59aea70287c86b848fee796386dcb6b4f7901ee4573f3f91f',
    factory=dict(address=ARBITRUM_SUSHI_FACTORY, version='sushiswap-v2', provenance_id='sushiswap-v2-arbitrum-original',
                 factory_code_sha256='ac64b67a48884da66006b81bf9f3c9507b8faf085eee24bbe5a79396b080e15c',
                 pool_code_sha256=ARBITRUM_SUSHI_PAIR_SHA256, since=259305679),
    new_pool='0xd2e73326e55244c279d398922cbd9d0635054df2', base_token=ARBITRUM_WETH,
    new_token='0x56b3890f1931440bb05386f5238d2537e1c21312', cross_dex_sell_amount=None,
    forward_amount=None, reverse_amount=None, expect_empty=True,
)

CASES['arbitrum-sushi-v2-follow'] = replace(
    CASES['arbitrum-sushi-v2'],
    sources=('https://arbitrum.gateway.tenderly.co', 'https://arb-mainnet.g.alchemy.com/public'),
    prior_sources=CASES['arbitrum-sushi-v2'].sources,
    prefetch_bulk_receipts=(True, False),
    quote_successors=(
        '0xb8214efa0c61a3216026b12aa7bd2262011ee0bd517a19c8f6b368e8eef42d16',
        '0xe0ca0967d72db583c102784f4c061cadf7a850e66b630c33c82a5410fee20da2',
    ),
)

CASES['polygon-follow'] = replace(
    CASES['polygon'],
    prefetch_bulk_receipts=(True, True),
    quote_successors=(
        '0x9a06977852fe925b595abf59ca2e882d546a75983beb1c4cbc0919885f89a13d',
        '0x3b8948b31649f0afdd89a69923d06d142c46a92ade104dd571f265588fc43f37',
    ),
)

_lfj_discovery = CASES['avalanche-lfj-discovery']
CASES['avalanche-lfj-funded'] = replace(
    _lfj_discovery,
    sources=(CASES['avalanche'].sources[0], _lfj_discovery.sources[0]), receipts_mode='per-tx',
    creation_height=32617460, creation_hash='0x02a734296e7225eb5e398dd87e884cc2208c860183bd9128b68c7f838d4afd8e',
    probe_height=32617459, probe_hash='0xf882cf3fc1e9ac10a27a3a47f33a7f8428955ded5439680bbda9624d2ce7b3bb',
    quote_height=32617508, quote_hash='0x84562260974bf731221c4a6432f39e13fd166c95ea940419a5326926ab17a635',
    static_pool=dict(AVALANCHE_USDT_USDC, v3=dict(AVALANCHE_USDT_USDC['v3'], tick_read_multicall=True)),
    factory=dict(_lfj_discovery.factory, since=32617460, lfj=dict(_lfj_discovery.factory['lfj'], token_code_sha256={
        _lfj_discovery.new_token: _lfj_discovery.factory['lfj']['token_code_sha256'][_lfj_discovery.new_token],
        LFJ_POOL['token1']: LFJ_POOL['lfj']['expected_token1_code_sha256'],
    })),
    base_token=LFJ_POOL['token1'], new_pool='0x2d8c887a9b691f2b185d76cb3f7408163bc6717d',
    expect_empty=False, lfj_quote_inputs=(1000, 100000), prefetch_bulk_receipts=(False, True),
)

CASES['avalanche-lfj-follow'] = replace(
    CASES['avalanche-lfj-funded'],
    quote_successors=(
        '0xd69af88099e240a951ebe626599a3b0aab642b5fc5618b6662d3e20fa67963a0',
        '0xc2a00b189a1758b04799404ecdd3a55cbb2e55cd75a3b8f0ee78cbab12480051',
    ),
)


CASES['slipstream'] = replace(
    CASES['base'],
    creation_height=48157126, creation_hash=SLIPSTREAM_CREATION,
    probe_height=48157125, probe_hash='0xd75271fe737c04b572c7f42426e5108221fa31b49cc15097c4387ee41ade0b02',
    quote_height=48157126, quote_hash=SLIPSTREAM_CREATION,
    factory=dict(
        address=SLIPSTREAM_FACTORY, version='aerodrome-slipstream', provenance_id='slipstream-base-original',
        factory_code_sha256='29a4d3127bb351bd76ca8a358395d1fab8e78e412e2a6bd126b929fe848354b6',
        pool_code_sha256='7fa75bb1ddfc1d399be748d957471bb8246b0bc09e19dd057b666eecb1dd93c2',
        pool_implementation='0xec8e5342b19977b4ef8892e02d8daecfa1315831',
        pool_implementation_code_sha256='32b6a58cda63ff463603ed87921decc25b2be3345e39314005a5c818df3e984a',
        since=48157126, max_initialized_ticks=128, max_steps=256,
        slipstream=dict(
            voter='0x16613524e02ad97edfef371bc883f2f5d6c480a5', origins=[SLIPSTREAM_ORIGIN], max_observations=128,
            swap_fee_module=dict(kind='dynamic', address='0x090b2a6bb475c00e2256e2095a60887cd710803b',
                                 expected_code_sha256='a8635209cdb0e4b9732691556d0d3f9b1cb210881272e8495f58a7ebce61661c'),
            unstaked_fee_module=dict(kind='custom', address='0x0ad08370c76ff426f534bb2affd9b5555338ee68',
                                     expected_code_sha256='bf863faad2faf3e4d296e50cba560dfecd89544cb5bd905a733381b3e9c52f6f'),
            token_code_sha256={
                SLIPSTREAM_TOKEN: 'e55a4217729b259eeca3e24cd8d2a4bc5932a513efa2af3212f6027fb17f4dd4',
                OP_STACK_WETH: '667c900c2c6da80d452501a9c6332e046384a0c438c3334ce6f71c86dd7b8735',
            },
        ),
    ),
    new_pool='0x93630ed14c0440de30fbefa9ae1d02fced855862', new_token=SLIPSTREAM_TOKEN,
    forward_amount=None, reverse_amount=None,
)

CASES['base-follow'] = replace(
    CASES['base'],
    prefetch_bulk_receipts=(True, True),
    quote_successors=(
        '0x9faaf01fd57c598e4c518f7add3725c8220c062f86fd8a040f529fc5baebeae4',
        '0x46ce190a9545ea503883ecf0ec9d92ba8053496df4d93fea543cdad61b98db05',
    ),
)

CASES['base-aerodrome-stable-uniswap'] = replace(
    CASES['base-follow'],
    static_pool=dict(id='0x9e8bfeb5c73f3f897bebdb49cc4161fece0b0c55', protocol='aerodrome-v2-stable',
                     token0='0x2ae3f1ec7f1f5012cfeab0185bfc7aa3cf0dec22', token1=OP_STACK_WETH,
                     fee_numerator=5, fee_denominator=10000, stable=AERODROME_IDENTITY),
    cross_dex_sell_amount=10**12,
)

CASES['slipstream-follow'] = replace(
    CASES['slipstream'],
    prefetch_bulk_receipts=(True, True),
    quote_successors=(
        '0x2d3864657cf946c2e6f25c48f187eb2b51063f4f1b2906af5c51f71583601507',
        '0x56be0a78243ec6f2b9be34a9f131aefd811ddecfe0351289dd646ca3f0c391ed',
    ),
)

CASES['slipstream-swaps-follow'] = replace(
    CASES['slipstream-follow'],
    quote_successors=(*CASES['slipstream-follow'].quote_successors,
                      '0xfacfc2b9acda5fe46fc4a36912c99bf1026933e11de9c6a6f868688d9145f604',
                      '0xad02e6bf991b52afdaf139f894c7d7c44a0efbb7315405c3ffd4f8f060b6e5fd'),
    expected_slipstream_swaps=((48157130, dict(
        tx_hash='0x4885559d9b8fd60d2b6279a9449eac7bf64cc5abc465761dc71608e09c432f03',
        tx_index=44, log_index=297, amount0_in='0', amount1_in='198000000000000000',
        amount0_out='49768957591105055774872270', amount1_out='0',
    )),),
)

SLIPSTREAM_SUCCESSOR_ARCHIVE = ROOT / ('integration/test/source/deployment-catalog/evidence/'
                                      'base-slipstream-fixed-successors-48157127-48157130.tar.gz')
SLIPSTREAM_SUCCESSOR_ARCHIVE_SHA256 = '55434947a2c0bbfafe6fe8cf7cbbd2a8d5812457bf508118f854e4577e4bb101'
SLIPSTREAM_SUCCESSOR_SOURCES = dict(base='https://mainnet.base.org', tenderly='https://base.gateway.tenderly.co')


def rpc_request_key(method, params):
    return json.dumps([method, params], sort_keys=True, separators=(',', ':'))


RPC_ERROR_ARCHIVE_KEY = 'rpc_errors'


def valid_rpc_error(value):
    return isinstance(value, dict) and type(value.get('code')) is int and isinstance(value.get('message'), str)


def capture_rpc_reply(endpoint, request, method):
    for delay in (1, 2, 4, 8, None):
        try:
            return rpc_reply(endpoint, request, method)
        except ValueError as exc:
            if delay is None or not any(error in str(exc) for error in ('curl: (28)', 'URL returned error: 429')):
                raise
            time.sleep(delay)


def capture_rpc_batch(endpoint, calls):
    request = [dict(jsonrpc='2.0', id=i, method=method, params=params)
               for i, (method, params) in enumerate(calls)]
    reply = capture_rpc_reply(endpoint, request, calls[0][0])
    require(isinstance(reply, list) and len(reply) == len(calls), 'FACTORY_RPC_BATCH_SIZE')
    values = {}
    for row in reply:
        require(isinstance(row, dict) and row.get('jsonrpc') == '2.0' and type(row.get('id')) is int
                and row['id'] not in values and 0 <= row['id'] < len(calls)
                and 'error' not in row and row.get('result') is not None, 'FACTORY_RPC_BATCH_REPLY')
        values[row['id']] = row['result']
    return [values[i] for i in range(len(calls))]


def load_slipstream_successors(case):
    """Index only the exact requests independently verified in the pinned Base archive."""
    require(case == CASES['slipstream-swaps-follow']
            and case.sources == tuple(SLIPSTREAM_SUCCESSOR_SOURCES.values()), 'SLIPSTREAM_SUCCESSOR_ARCHIVE_SCOPE')
    with SLIPSTREAM_SUCCESSOR_ARCHIVE.open('rb') as source:
        compressed = source.read((1 << 20) + 1)
    require(len(compressed) <= 1 << 20
            and hashlib.sha256(compressed).hexdigest() == SLIPSTREAM_SUCCESSOR_ARCHIVE_SHA256,
            'SLIPSTREAM_SUCCESSOR_ARCHIVE_DIGEST')
    blocks = tuple(enumerate(case.quote_successors, case.creation_height + 1))
    files = {'capture.json', 'verification.json', 'verify.cjs'} | {
        f'{label}-{height}-{kind}.json' for label in SLIPSTREAM_SUCCESSOR_SOURCES
        for height, _ in blocks for kind in ('block', 'receipts')}
    raw_by_name = {}
    with tarfile.open(fileobj=io.BytesIO(compressed), mode='r:gz') as archive:
        for item in archive:
            require(item.isfile() and item.name in files and item.name not in raw_by_name
                    and 0 < item.size <= 1 << 20, 'SLIPSTREAM_SUCCESSOR_ARCHIVE_MEMBER')
            raw = archive.extractfile(item).read((1 << 20) + 1)
            require(len(raw) == item.size, 'SLIPSTREAM_SUCCESSOR_ARCHIVE_MEMBER')
            raw_by_name[item.name] = raw
    require(raw_by_name.keys() == files, 'SLIPSTREAM_SUCCESSOR_ARCHIVE_FILES')
    manifest_bytes = raw_by_name['capture.json']
    manifest = json.loads(manifest_bytes, object_pairs_hook=unique_json_pairs)
    report = json.loads(raw_by_name['verification.json'], object_pairs_hook=unique_json_pairs)
    require(manifest['chain_id'] == report['chain_id'] == 8453 and report['previous_anchor'] == case.creation_hash
            and report['capture_sha256'] == hashlib.sha256(manifest_bytes).hexdigest()
            and manifest['sources'].keys() == SLIPSTREAM_SUCCESSOR_SOURCES.keys(), 'SLIPSTREAM_SUCCESSOR_ARCHIVE_CHAIN')
    records = {source: {} for source in case.sources}
    for (height, block_hash), result in zip(blocks, report['blocks'], strict=True):
        previous = case.creation_hash if height == case.creation_height + 1 else case.quote_successors[height - case.creation_height - 2]
        require((result['height'], result['hash'], result['parent_hash']) == (height, block_hash, previous)
                and result['providers'].keys() == SLIPSTREAM_SUCCESSOR_SOURCES.keys(), 'SLIPSTREAM_SUCCESSOR_ARCHIVE_ANCHOR')
        for label, source in SLIPSTREAM_SUCCESSOR_SOURCES.items():
            manifest_source = manifest['sources'][label]
            provider = result['providers'][label]
            require(manifest_source['endpoint'] == provider['endpoint'] == source
                    and len(manifest_source['rpc']) == 2 * len(blocks)
                    and provider['native_body_transactions_verified'] is True, 'SLIPSTREAM_SUCCESSOR_ARCHIVE_SOURCE')
            archived = {}
            for kind, method, params in (('block', 'eth_getBlockByHash', [block_hash, True]),
                                         ('receipts', 'eth_getBlockReceipts', [block_hash])):
                filename = f'{label}-{height}-{kind}.json'
                requests = [entry for entry in manifest_source['rpc'] if entry['path'] == filename]
                require(len(requests) == 1, 'SLIPSTREAM_SUCCESSOR_ARCHIVE_REQUEST')
                entry, = requests
                payload = raw_by_name[filename]
                require(entry['height'] == height and entry['http_status'] == 200
                        and entry['request'] == dict(jsonrpc='2.0', id=1, method=method, params=params)
                        and entry['bytes'] == len(payload) and entry['sha256'] == hashlib.sha256(payload).hexdigest(),
                        'SLIPSTREAM_SUCCESSOR_ARCHIVE_REQUEST')
                reply = json.loads(payload, object_pairs_hook=unique_json_pairs)
                require(reply.keys() == {'id', 'jsonrpc', 'result'} and reply['jsonrpc'] == '2.0'
                        and type(reply['id']) is int and reply['id'] == 1, 'SLIPSTREAM_SUCCESSOR_ARCHIVE_REPLY')
                archived[rpc_request_key(method, params)] = reply['result']
            block = archived[rpc_request_key('eth_getBlockByHash', [block_hash, True])]
            receipts = archived[rpc_request_key('eth_getBlockReceipts', [block_hash])]
            txs = block['transactions']
            require(block['number'] == hex(height) and block['hash'] == block_hash and block['parentHash'] == previous
                    and block['receiptsRoot'] == provider['receipts_root']
                    and len(txs) == len(receipts) == provider['receipt_count']
                    and len({tx['hash'] for tx in txs}) == len(txs), 'SLIPSTREAM_SUCCESSOR_ARCHIVE_BLOCK')
            require(all(tx['blockHash'] == row['blockHash'] == block_hash
                        and tx['blockNumber'] == row['blockNumber'] == hex(height)
                        and tx['transactionIndex'] == row['transactionIndex'] == hex(index)
                        and tx['hash'] == row['transactionHash']
                        for index, (tx, row) in enumerate(zip(txs, receipts, strict=True))),
                    'SLIPSTREAM_SUCCESSOR_ARCHIVE_RECEIPTS')
            records[source][height] = archived
    return records


def load_slipstream_prefix(case):
    require(case == CASES['slipstream-swaps-follow']
            and case.sources == tuple(SLIPSTREAM_SUCCESSOR_SOURCES.values()), 'SLIPSTREAM_PREFIX_ARCHIVE_SCOPE')
    packed = base_fixed_prefix.verify_archive(base_fixed_prefix.ARCHIVE, base_fixed_prefix.ARCHIVE_SHA256)
    anchors = ((case.probe_height, case.probe_hash), (case.creation_height, case.creation_hash))
    require(packed.keys() == {(source, height) for source in case.sources for height, _ in anchors},
            'SLIPSTREAM_PREFIX_ARCHIVE_SOURCES')
    records = {source: {} for source in case.sources}
    for source in case.sources:
        for height, block_hash in anchors:
            block, receipts = packed[source, height]
            require(block['hash'] == block_hash and block['number'] == hex(height)
                    and (height == case.probe_height or block['parentHash'] == case.probe_hash),
                    'SLIPSTREAM_PREFIX_ARCHIVE_ANCHOR')
            records[source][height] = {
                rpc_request_key('eth_getBlockByHash', [block_hash, True]): block,
                rpc_request_key('eth_getBlockReceipts', [block_hash]): receipts,
            }
    return records


def check_sealed_header(block, full, sealed):
    body_key = rpc_request_key('eth_getBlockByHash', [block['hash'], True])
    receipt_key = rpc_request_key('eth_getBlockReceipts', [block['hash']])
    require(sealed.keys() == {body_key, receipt_key}, 'SLIPSTREAM_SUCCESSOR_PREFETCH_HASH')
    sealed_body = sealed[body_key]
    require(all(block[name] == full[name] == sealed_body[name]
                for name in ('number', 'hash', 'parentHash', 'timestamp', 'stateRoot', 'receiptsRoot',
                             'transactionsRoot', 'withdrawalsRoot'))
            and block['transactions'] == [tx['hash'] for tx in full['transactions']]
            == [tx['hash'] for tx in sealed_body['transactions']], 'SLIPSTREAM_SUCCESSOR_PREFETCH_HEADER')


def check_sealed_prefix(case, recorded, digest, successors_digest):
    require(digest == base_fixed_prefix.ARCHIVE_SHA256 and successors_digest == SLIPSTREAM_SUCCESSOR_ARCHIVE_SHA256,
            'SLIPSTREAM_PREFIX_ARCHIVE_BINDING')
    for source, blocks in load_slipstream_prefix(case).items():
        archive = recorded[source]
        for height, sealed in blocks.items():
            require(all(canonical(archive.get(key)) == canonical(value) for key, value in sealed.items()),
                    'SLIPSTREAM_PREFIX_ARCHIVE_REPLAY')
            check_sealed_header(archive[rpc_request_key('eth_getBlockByNumber', [hex(height), False])],
                                archive[rpc_request_key('eth_getBlockByNumber', [hex(height), True])], sealed)


def prefetch_evm_block(endpoint, height, bulk_receipts, *, sealed=None):
    block_calls = [('eth_getBlockByNumber', [hex(height), full]) for full in (False, True)]
    block, full = capture_rpc_batch(endpoint, block_calls)
    txs = block['transactions']
    require(block['number'] == full['number'] == hex(height) and block['hash'] == full['hash']
            and txs == [tx['hash'] for tx in full['transactions']], 'FACTORY_BLOCK_CAPTURE_IDENTITY')
    if sealed is not None:
        require(bulk_receipts, 'SLIPSTREAM_SUCCESSOR_PREFETCH_HASH')
        check_sealed_header(block, full, sealed)
        # Height queries are live inputs. The original hash queries stay in their own RPC keys.
        return {**sealed, **{rpc_request_key(method, params): value
                            for (method, params), value in zip(block_calls, (block, full), strict=True)}}
    receipt_calls = [('eth_getTransactionReceipt', [tx]) for tx in txs]
    if bulk_receipts:
        method = 'eth_getBlockReceipts'
        request = dict(jsonrpc='2.0', id=0, method=method, params=[block['hash']])
        reply = capture_rpc_reply(endpoint, request, method)
        require(isinstance(reply, dict) and reply.get('jsonrpc') == '2.0' and reply.get('id') == 0
                and 'error' not in reply and isinstance(reply.get('result'), list),
                'FACTORY_RPC_BLOCK_RECEIPTS_REPLY')
        receipts = reply['result']
    else:
        receipts = [row for start in range(0, len(receipt_calls), 10)
                    for row in capture_rpc_batch(endpoint, receipt_calls[start:start + 10])]
    require(all(row['blockHash'] == block['hash'] and row['transactionHash'] == tx
                for tx, row in zip(txs, receipts, strict=True)), 'FACTORY_RECEIPT_CAPTURE_IDENTITY')
    recorded = {rpc_request_key(method, params): value
                for (method, params), value in zip(block_calls + receipt_calls, [block, full] + receipts, strict=True)}
    if bulk_receipts:
        recorded[rpc_request_key('eth_getBlockReceipts', [block['hash']])] = receipts
    return recorded


def prefetch_receipts(case, *, sealed=None):
    def read_source(endpoint, bulk_receipts):
        identity_calls = [('eth_chainId', []), ('eth_getBlockByNumber', ['0x0', False])]
        chain_id, genesis = capture_rpc_batch(endpoint, identity_calls)
        require(chain_id == hex(int(case.chain.split(':')[1])) and genesis['hash'] == case.genesis,
                'FACTORY_RPC_CHAIN_IDENTITY')
        recorded = {rpc_request_key(method, params): value
                    for (method, params), value in zip(identity_calls, (chain_id, genesis), strict=True)}
        for height in range(case.probe_height, case.quote_height + 1):
            originals = sealed[endpoint].get(height) if sealed is not None else None
            recorded.update(prefetch_evm_block(endpoint, height, bulk_receipts, sealed=originals))
        return recorded

    with ThreadPoolExecutor(max_workers=len(case.sources)) as workers:
        sources = {endpoint: workers.submit(read_source, endpoint, bulk)
                   for endpoint, bulk in zip(case.sources, case.prefetch_bulk_receipts, strict=True)}
        return {endpoint: task.result() for endpoint, task in sources.items()}


def proxy(stack, source, current_height, recorded=None, *, record_state=False, retain_all=False, offline=False,
          offline_miss=None, available=None, allowed_methods=None, proof_archive=None, supplement=None,
          offline_methods=(), replay_proof_error=None):
    if replay_proof_error is not None:
        require(offline and recorded is not None and proof_archive is None and supplement is None,
                'RPC_PROOF_ERROR_REPLAY_ONLY')
    class Server(ThreadingHTTPServer):
        request_queue_size = 128

    failures = set()
    failure_lock = threading.Lock()
    archive_lock = threading.Lock()
    host = urllib.parse.urlsplit(source).hostname
    if retain_all:
        require(recorded is not None, 'FACTORY_RPC_CAPTURE_REQUIRED')
        recorded_errors = recorded.setdefault(RPC_ERROR_ARCHIVE_KEY, {})
    else:
        recorded_errors = recorded.get(RPC_ERROR_ARCHIVE_KEY, {}) if recorded is not None else {}

    def note_failure(methods, status, curl_code, rpc_errors=()):
        failure = (methods, status, curl_code, rpc_errors)
        with failure_lock:
            if failure in failures:
                return
            failures.add(failure)
        detail = f' RPC_ERRORS={rpc_errors}' if rpc_errors else ''
        print(f'RPC proxy {host}: methods={methods} HTTP={status} curl={curl_code}{detail}',
              file=sys.stderr, flush=True)

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_POST(self):
            if available is not None and not available.wait(25):
                self.send_error(503, 'Controlled history RPC is not released')
                return
            size = int(self.headers.get('Content-Length', '0'))
            if not 0 < size <= 1 << 20:
                self.send_error(400)
                return
            query = json.loads(self.rfile.read(size))
            requests = query if isinstance(query, list) else [query]
            if allowed_methods is not None and (not requests or any(
                    not isinstance(request, dict) or not isinstance(request.get('method'), str)
                    or request['method'] not in allowed_methods for request in requests)):
                if offline_miss is not None:
                    offline_miss.set()
                self.send_error(403, 'RPC method outside the read-only window')
                return
            height = current_height()
            for request in requests:
                if (request['method'] == 'eth_getBlockByNumber'
                        and request['params'][0] in ('latest', 'safe', 'finalized')):
                    request['params'][0] = hex(height)
            keys = [rpc_request_key(request['method'], request.get('params', [])) for request in requests]
            if supplement is not None:
                try:
                    require(offline and recorded is not None and offline_miss is not None, 'RPC_SUPPLEMENT_MODE')
                    supplement.fill(source, requests)
                except (ValueError, OSError, subprocess.TimeoutExpired) as exc:
                    if offline_miss is not None:
                        offline_miss.set()
                    print(f'RPC supplement: {str(exc)[:240]}', file=sys.stderr, flush=True)
                    self.send_error(502, 'Supplemental RPC verification failed')
                    return
            if proof_archive is not None and any(request['method'] == 'eth_getProof' for request in requests):
                if not all(request['method'] == 'eth_getProof' for request in requests):
                    if offline_miss is not None:
                        offline_miss.set()
                    self.send_error(502, 'Archived proofs require a proof-only request')
                    return
                values = [proof_archive.lookup(request.get('params', [])) for request in requests]
                with archive_lock:
                    missing = any(value is None or offline and (key not in recorded or recorded[key] != value)
                                  for key, value in zip(keys, values, strict=True))
                    if not missing and retain_all:
                        for key, value in zip(keys, values, strict=True):
                            recorded[key] = value
                if missing:
                    if offline_miss is not None:
                        offline_miss.set()
                    note_failure(('eth_getProof',), 502, 0)
                    self.send_error(502, 'Exact proof absent from bound archive or replay transcript')
                    return
                replies = [dict(jsonrpc='2.0', id=request['id'], result=value)
                           for request, value in zip(requests, values, strict=True)]
                status = 200
            elif len(requests) == 1 and requests[0]['method'] == 'eth_blockNumber':
                replies = [dict(jsonrpc='2.0', id=requests[0]['id'], result=hex(height))]
                status = 200
            elif recorded is not None and keys and all(key in recorded or (offline and key in recorded_errors)
                                                       for key in keys):
                replies = []
                for request, key in zip(requests, keys, strict=True):
                    reply = dict(jsonrpc='2.0', id=request['id'])
                    error = (replay_proof_error(request['params']) if replay_proof_error is not None
                             and key in recorded and request['method'] == 'eth_getProof' else None)
                    if error is not None:
                        reply['error'] = error
                    elif key in recorded:
                        reply['result'] = recorded[key]
                    else:
                        reply['error'] = recorded_errors[key]
                    replies.append(reply)
                status = 200
            elif offline or any(request['method'] in offline_methods for request in requests):
                missing = tuple(sorted({request['method'] for request, key in zip(requests, keys, strict=True)
                                        if (recorded is None or key not in recorded) and key not in recorded_errors}))
                if offline_miss is not None:
                    offline_miss.set()
                note_failure(missing, 502, 0)
                self.send_error(502, 'RPC response absent from retained evidence')
                return
            else:
                replies = None
                upstream = subprocess.run(
                    ['curl', '-sS', '--max-time', '9', '--max-filesize', str(16 << 20),
                     '-H', 'content-type: application/json', '--data-binary', '@-', '--write-out', '%{http_code}', source],
                    input=json.dumps(query).encode(), capture_output=True,
                )
                status = 502 if upstream.returncode else int(upstream.stdout[-3:])
                methods = tuple(sorted({request['method'] for request in requests}))
                if status != 200:
                    note_failure(methods, status, upstream.returncode)
                if upstream.returncode:
                    self.send_error(502)
                    return
                payload = upstream.stdout[:-3]
                record_call = (record_state and status == 200 and not isinstance(query, list)
                               and query['method'] in ('eth_call', 'eth_getBalance', 'eth_getCode', 'eth_getStorageAt')
                               and isinstance(query['params'][-1], dict)
                               and query['params'][-1].get('requireCanonical') is True
                               and 'blockHash' in query['params'][-1])
                reply = None
                if status == 200 and (retain_all or len(payload) <= 1 << 20 or record_call or 'eth_getProof' in methods):
                    try:
                        reply = json.loads(payload)
                    except ValueError:
                        pass
                    errors = set()
                    for item in reply if isinstance(reply, list) else [reply]:
                        error = item.get('error') if isinstance(item, dict) else None
                        code = error.get('code') if isinstance(error, dict) else None
                        if type(code) is int:
                            errors.add(code)
                    if errors:
                        note_failure(methods, status, upstream.returncode, tuple(sorted(errors)))
                if (record_call and isinstance(reply, dict) and reply.get('jsonrpc') == '2.0'
                        and reply.get('id') == query['id'] and 'error' not in reply
                        and isinstance(reply.get('result'), str) and reply['result'].startswith('0x')):
                    recorded.setdefault(keys[0], reply['result'])
                if retain_all and isinstance(reply, (dict, list)):
                    results = reply if isinstance(reply, list) else [reply]
                    by_id = {item['id']: item for item in results if isinstance(item, dict)
                             and item.get('jsonrpc') == '2.0' and type(item.get('id')) is int}
                    conflict = False
                    with archive_lock:
                        for request, key in zip(requests, keys, strict=True):
                            row = by_id.get(request['id'], {})
                            if 'error' not in row and 'result' in row:
                                if recorded.setdefault(key, row['result']) != row['result']:
                                    conflict = True
                                    break
                                recorded_errors.pop(key, None)
                            elif 'result' not in row and key not in recorded and valid_rpc_error(row.get('error')):
                                recorded_errors[key] = row['error']
                    if conflict:
                        note_failure(methods, 502, upstream.returncode)
                        self.send_error(502, 'RPC response conflicts with retained evidence')
                        return
            if replies is not None:
                payload = json.dumps(replies if isinstance(query, list) else replies[0]).encode()
            self.send_response(status)
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(payload)))
            self.end_headers()
            try:
                self.wfile.write(payload)
            except (BrokenPipeError, ConnectionResetError):
                return

    server = stack.enter_context(Server(('127.0.0.1', 0), Handler))
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    stack.callback(server.shutdown)
    return f'http://127.0.0.1:{server.server_port}'


def configure_proof_rpc(stack, chain, source, current_height, block_number, storage_batch_size=0, **proxy_options):
    if source:
        chain['proof_rpc_url'] = proxy(stack, source, current_height, **proxy_options)
        if block_number:
            chain['proof_rpc_block_number'] = True
        if storage_batch_size:
            chain['proof_rpc_storage_batch_size'] = storage_batch_size


def stop(child):
    if child.poll() is None:
        child.terminate()
        try:
            child.wait(timeout=12)
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait()


def start(stack, service, config, directory, binary, *, arguments=()):
    path = save_config(directory, config)
    command = [str(binary), '--config', str(path)] if binary else service_command(service, path)
    log = stack.enter_context((directory / 'service.log').open('a'))
    child = subprocess.Popen([*command, *arguments], cwd=ROOT / service, stdout=log, stderr=subprocess.STDOUT)
    stack.callback(stop, child)
    return child


def wait(child, url, token, predicate, timeout=150):
    deadline = time.monotonic() + timeout
    while True:
        response = read_http(url, token)
        body = response.get('body', {})
        if response['status'] == 200 and predicate(body):
            return body
        if child.poll() is not None or time.monotonic() >= deadline:
            raise RuntimeError(f'{url}: {str(response)[:1800]}')
        time.sleep(.6)


def ensure_scope(url, token, generation, pool_ids):
    request = urllib.request.Request(
        url, data=json.dumps(dict(pool_ids=sorted(pool_ids), expected_online_generation=generation)).encode(),
        headers={'Authorization': 'Bearer ' + token, 'Content-Type': 'application/json'},
    )
    deadline = time.monotonic() + 90
    while True:
        try:
            with urllib.request.urlopen(request, timeout=65) as response:
                return json.load(response)
        except urllib.error.HTTPError as error:
            if error.code != 429 or time.monotonic() >= deadline:
                raise
        time.sleep(.4)


def exact_in(router, token, case, sell, buy, amount, hops):
    body = dict(chainKey=case.chain, kind='EXACT_IN', sellToken=sell, buyToken=buy, sellAmount=amount,
                slippageBps=50, verification='FAST', constraints=dict(maxHops=hops))
    return read_http(router + '/v1/quote', token, body)


def quote(router, token, case, sell, buy, amount, expected, pool_path=None, *, intermediate=None):
    pool_path = [case.new_pool] if pool_path is None else pool_path
    response = exact_in(router, token, case, sell, buy, amount, len(pool_path))
    require(response['status'] == 200, f'FACTORY_QUOTE_FAILED: {str(response)[:500]}')
    result = response['body']
    routes = result['routes']
    require(result['estimateOnly'] and len(routes) == 1
            and [edge['pool_id'] for edge in routes[0]['path']['edges']] == pool_path
            and result['grossBuyAmount'] == expected, 'FACTORY_QUOTE_AMOUNT_OR_ROUTE_MISMATCH')
    if intermediate is not None:
        settlement, = result.get('routeSettlements', [])
        middle_token, middle_amount = intermediate
        require(settlement == dict(routeIndex=0, tokens=[sell, middle_token, buy],
                                   amounts=[amount, str(middle_amount), expected],
                                   amountUnits=['token-atom'] * 3),
                'FACTORY_EXACT_IN_INTERMEDIATE_SETTLEMENT_MISMATCH')
    return result


def uses_stable_curve(pool):
    return pool['protocol'] in ('velodrome-v2-stable', 'aerodrome-v2-stable')


def stable_input_reference(call, pool):
    address = pool['id']
    meta = call(address, '0x392f37e9')
    require(len(meta) == 450, 'STABLE_POOL_METADATA')
    scale0, scale1, reserve0, reserve1, stable, token0, token1 = (
        int(meta[offset:offset + 64], 16) for offset in range(2, len(meta), 64)
    )
    fee = int(call(pool['stable']['expected_factory'], f'0xcc56b2c5{address[2:]:0>64}{1:064x}'), 16)
    require(stable == 1 and (token0, token1) == (int(pool['token0'], 16), int(pool['token1'], 16))
            and min(scale0, scale1, reserve0, reserve1) > 0 and 0 <= fee <= 300, 'STABLE_POOL_PARAMETERS')

    one = 10**18

    def invariant(balance0, balance1):
        x, y = balance0 * one // scale0, balance1 * one // scale1
        return (x * y // one) * (x * x // one + y * y // one) // one

    before = invariant(reserve0, reserve1)

    def required(target, sell, upper):
        # swap checks _k after delivering exactly target. getAmountOut may
        # return a smaller safe amount on a flat integer-invariant interval.
        zero_for_one = sell == pool['token0']
        reserve_out = reserve1 if zero_for_one else reserve0
        require(0 < target < reserve_out and before > 0, 'STABLE_POOL_EXACT_OUT_PARAMETERS')

        def settles(gross):
            net = gross - gross * fee // 10_000
            if zero_for_one:
                return invariant(reserve0 + net, reserve1 - target) >= before
            return invariant(reserve0 - target, reserve1 + net) >= before

        require(upper > 0 and settles(upper), 'STABLE_POOL_EXACT_OUT_BRACKET')
        low, high = 1, upper
        while low < high:
            middle = (low + high) // 2
            if settles(middle):
                high = middle
            else:
                low = middle + 1
        return low

    return required


def v2_pair_reference(call, pool):
    pair = pool['id']
    for selector, address in (
        ('0xc45a0155', pool['v2']['expected_factory']),
        ('0x0dfe1681', pool['token0']),
        ('0xd21220a7', pool['token1']),
    ):
        require(call(pair, selector) == '0x' + address[2:].zfill(64), 'V2_REFERENCE_PAIR_IDENTITY')
    reserves = call(pair, '0x0902f1ac')
    require(len(reserves) == 194, 'V2_REFERENCE_RESERVES')
    reserve0, reserve1 = int(reserves[2:66], 16), int(reserves[66:130], 16)
    fee_denominator = pool['fee_denominator']
    fee_multiplier = fee_denominator - pool['fee_numerator']
    require(min(reserve0, reserve1, fee_multiplier) > 0, 'V2_REFERENCE_PARAMETERS')

    def output(amount, sell):
        reserve_in, reserve_out = (reserve0, reserve1) if sell == pool['token0'] else (reserve1, reserve0)
        net = amount * fee_multiplier
        return net * reserve_out // (reserve_in * fee_denominator + net)

    def required(target, sell, _upper):
        reserve_in, reserve_out = (reserve0, reserve1) if sell == pool['token0'] else (reserve1, reserve0)
        require(0 < target < reserve_out, 'V2_REFERENCE_OUTPUT_RANGE')
        denominator = (reserve_out - target) * fee_multiplier
        amount = (reserve_in * target * fee_denominator + denominator - 1) // denominator
        require(output(amount - 1, sell) < target <= output(amount, sell), 'V2_REFERENCE_INPUT_BOUNDARY')
        return amount

    return output, required


def static_pool_reference(case, endpoint):
    pool = case.static_pool
    tag = hex(case.quote_height)

    def call(to, data):
        return rpc(endpoint, 'eth_call', [dict(to=to, data=data), tag])

    def check_block():
        block = rpc(endpoint, 'eth_getBlockByNumber', [tag, False])
        require(block['number'] == tag and block['hash'] == case.quote_hash,
                'STATIC_POOL_BLOCK_CHANGED')

    check_block()
    stable = uses_stable_curve(pool)
    if 'v2' in pool:
        output, required = v2_pair_reference(call, pool)
    else:
        def output(amount, sell):
            return pool_amount_out(call, pool['id'], amount, sell)

        def required(target, sell, _upper):
            return volatile_required_input(call, pool, target, sell)

        if stable:
            required = stable_input_reference(call, pool)
    references = []
    for sell in (pool['token0'], pool['token1']):
        amount = 10**18
        if not stable:
            decimals = int(call(sell, '0x313ce567'), 16)
            require(0 <= decimals <= 18, 'STATIC_POOL_TOKEN_DECIMALS')
            amount = 10**max(decimals - 2, 0)
        target = output(amount, sell)
        references.append((str(amount), (str(required(target, sell, amount)), str(target))))
    check_block()
    return tuple(references)


def check_static_pool_quotes(router, token, case, snapshot, reference):
    pool = case.static_pool
    (forward_input, forward_target), (reverse_input, reverse_target) = reference
    path = [pool['id']]
    forward = quote(router, token, case, pool['token0'], pool['token1'], forward_input, forward_target[1], path)
    reverse = quote(router, token, case, pool['token1'], pool['token0'], reverse_input, reverse_target[1], path)
    require(forward['snapshotRef'] == reverse['snapshotRef'] == snapshot,
            'STATIC_POOL_SNAPSHOT_CHANGED')
    exact_out = check_exact_out(router, token, case, snapshot, (
        (pool['token0'], pool['token1'], forward_target, path),
        (pool['token1'], pool['token0'], reverse_target, path),
    ))
    return dict(forward=forward, reverse=reverse, exact_out=exact_out)


def write_window_report(out, report):
    from quote_window_coverage import observed_quote_coverage
    report['observed_quote_coverage'] = observed_quote_coverage(report)
    (out / 'report.json').write_text(json.dumps(report, indent=2) + '\n')


def volatile_required_input(call, pool, output, sell):
    reserves = call(pool['id'], '0x0902f1ac')
    require(isinstance(reserves, str) and len(reserves) == 194, 'VOLATILE_POOL_RESERVES')
    reserve0, reserve1 = int(reserves[2:66], 16), int(reserves[66:130], 16)
    reserve_in, reserve_out = (reserve0, reserve1) if sell == pool['token0'] else (reserve1, reserve0)
    fee = int(call(pool['stable']['expected_factory'], f"0xcc56b2c5{pool['id'][2:].zfill(64)}{0:064x}"), 16)
    gross = volatile_minimum_input(reserve_in, reserve_out, output, fee)
    require(pool_amount_out(call, pool['id'], gross - 1, sell) < output
            <= pool_amount_out(call, pool['id'], gross, sell), 'VOLATILE_EXACT_OUT_BOUNDARY')
    return gross


def discovered_volatile_reference(case, endpoint):
    anchor = dict(blockHash=case.quote_hash, requireCanonical=True)
    address = case.new_pool
    factory = case.factory['address']
    token0, token1 = sorted((case.base_token, case.new_token))
    actual_factory, = abi_words(endpoint, address, '0xc45a0155', anchor, 1, read=rpc)
    _, _, _, _, stable, first, second = abi_words(endpoint, address, '0x392f37e9', anchor, 7, read=rpc)
    require(actual_factory == int(factory, 16) and not stable
            and (first, second) == (int(token0, 16), int(token1, 16)), 'DISCOVERED_VOLATILE_IDENTITY')
    pool = dict(id=address, token0=token0, token1=token1, stable=dict(expected_factory=factory))

    def call(to, data):
        return rpc(endpoint, 'eth_call', [dict(to=to, data=data), anchor])

    forward = pool_amount_out(call, address, int(case.sell_amount), case.base_token)
    reverse = pool_amount_out(call, address, forward, case.new_token)
    require((str(forward), str(reverse)) == (case.forward_amount, case.reverse_amount),
            'DISCOVERED_VOLATILE_PINNED_QUOTE_CHANGED')
    return (volatile_required_input(call, pool, forward, case.base_token),
            volatile_required_input(call, pool, reverse, case.new_token))


def check_discovered_volatile_quotes(case, report, required_inputs):
    snapshot = report['scope']['snapshot_ref']
    view = hashlib.sha256(canonical(snapshot).encode()).hexdigest()
    require(snapshot['block']['hash'] == case.quote_hash and snapshot['block']['number_or_slot'] == case.quote_height
            and snapshot['block']['chain_key'] == case.chain, 'DISCOVERED_VOLATILE_ANCHOR')
    directions = (
        (case.base_token, case.new_token, case.sell_amount, case.forward_amount, report['forward']),
        (case.new_token, case.base_token, case.forward_amount, case.reverse_amount, report['reverse']),
    )
    for (sell, buy, given, target, incoming), required, outgoing in zip(
            directions, required_inputs, report['exact_out'], strict=True):
        for kind, amount, result in (('EXACT_IN', given, incoming), ('EXACT_OUT', str(required), outgoing)):
            require(result.get('kind') == kind and result.get('estimateOnly') is True
                    and result.get('sellToken') == sell and result.get('buyToken') == buy
                    and result.get('chainKey') == case.chain and result.get('snapshotRef') == snapshot
                    and result.get('quoteViewId') == view and result.get('grossBuyAmount') == target
                    and result.get('refund') == '0', 'DISCOVERED_VOLATILE_BINDING')
            route, = result['routes']
            path = route['path'] if kind == 'EXACT_IN' else route
            edge, = path['edges']
            require(path.get('tokens') == [sell, buy] and edge.get('pool_id') == case.new_pool
                    and edge.get('to') == buy and edge.get('zero_for_one') is (sell < buy)
                    and edge.get('protocol') == case.factory['version'] + '-volatile'
                    and route.get('amount_in') == amount and route.get('amount_out') == target,
                    'DISCOVERED_VOLATILE_ROUTE')
            if kind == 'EXACT_IN':
                require(result.get('sellAmount') == result.get('consumedIn') == amount
                        and path.get('amount_in') == amount and path.get('amount_out') == target,
                        'DISCOVERED_VOLATILE_INPUT')
                continue
            require(result.get('inputBudget') == result.get('maxSellAmount') == str(required * 2)
                    and result.get('requiredSellAmount') == result.get('unusedInputBudget') == amount
                    and result.get('buyAmount') == result.get('minBuyAmount') == target
                    and result.get('outputSurplus') == '0' and result.get('intermediateSurplus') == {}
                    and route.get('amounts') == [amount, target] and route.get('factory') == case.factory['address'],
                    'DISCOVERED_VOLATILE_BUDGET')
            hop = dict(poolId=case.new_pool, tokenIn=sell, tokenOut=buy, amountIn=amount,
                       amountDelivered=target, inputUnit='token-atom', outputUnit='token-atom')
            require(result.get('routeSettlements') == [
                dict(routeIndex=0, hops=[hop], targetOutput=target, outputSurplus='0')
            ], 'DISCOVERED_VOLATILE_SETTLEMENT')


def v3_direct_amounts(case, quoter):
    sell, buy = case.base_token, case.new_token
    forward = quoter(int(case.sell_amount), sell, buy)
    reverse = quoter(forward, buy, sell)
    exact_out = (quoter(forward, sell, buy, exact_out=True),
                 quoter(reverse, buy, sell, exact_out=True))
    return str(forward), str(reverse), exact_out


def pancake_swap_storage_reference(case, endpoint, ticks, block):
    tag = hex(case.quote_height)
    pool = case.new_pool

    def verify_block():
        header = rpc(endpoint, 'eth_getBlockByNumber', [tag, False])
        require(header['number'] == tag and header['hash'] == block['hash'] == case.quote_hash
                and int(header['timestamp'], 16) * 1000 == block['timestamp_ms'],
                'PANCAKE_V3_SWAP_STATE_BLOCK_CHANGED')

    def decoded_calls(requests):
        calls = [('eth_call', [dict(to=pool, data=data), tag]) for data, _ in requests]
        values = []
        for start in range(0, len(calls), 10):
            values.extend(capture_rpc_batch(endpoint, calls[start:start + 10]))
        words = []
        for result, (_, count) in zip(values, requests, strict=True):
            require(isinstance(result, str) and result.startswith('0x') and len(result) == 2 + 64 * count,
                    'PANCAKE_V3_SWAP_STATE_ABI')
            raw = bytes.fromhex(result[2:])
            words.append([raw[start:start + 32] for start in range(0, len(raw), 32)])
        return words

    def uint(word, width):
        value = int.from_bytes(word, 'big')
        require(value < 1 << width, 'PANCAKE_V3_SWAP_STATE_ABI_WIDTH')
        return value

    def signed(word, width):
        value = int.from_bytes(word, 'big', signed=True)
        require(-(1 << (width - 1)) <= value < 1 << (width - 1), 'PANCAKE_V3_SWAP_STATE_ABI_WIDTH')
        return value

    verify_block()
    slot0, global0, global1, protocol, lm = decoded_calls([
        ('0x3850c7bd', 7), ('0xf3058399', 1), ('0x46141319', 1),
        ('0x1ad8b03b', 2), ('0x540d4918', 1),
    ])
    require(uint(slot0[6], 8) == 1 and uint(lm[0], 160) == 0, 'PANCAKE_V3_SWAP_STATE_SCOPE')
    index, cardinality, cardinality_next = (uint(slot0[i], 16) for i in (2, 3, 4))
    require(index < cardinality <= cardinality_next, 'PANCAKE_V3_SWAP_STATE_CARDINALITY')
    head, *outside = decoded_calls(
        [(f'0x252c09d7{index:064x}', 4)]
        + [(f'0xf30dba93{tick % (1 << 256):064x}', 8) for tick in ticks]
    )
    require(uint(head[3], 8) == 1, 'PANCAKE_V3_SWAP_STATE_OBSERVATION')
    tick_fees, tick_oracle = [], []
    for tick, row in zip(ticks, outside, strict=True):
        require(uint(row[7], 8) == 1, 'PANCAKE_V3_SWAP_STATE_TICK')
        tick_fees.append(dict(tick=tick, fee_growth_outside0_x128=str(uint(row[2], 256)),
                              fee_growth_outside1_x128=str(uint(row[3], 256))))
        tick_oracle.append(dict(tick=tick, tick_cumulative_outside=str(signed(row[4], 56)),
                                seconds_per_liquidity_outside_x128=str(uint(row[5], 160)),
                                seconds_outside=uint(row[6], 32)))
    verify_block()
    fees = dict(fee_growth_global0_x128=str(uint(global0[0], 256)), fee_growth_global1_x128=str(uint(global1[0], 256)),
                protocol_fees0=str(uint(protocol[0], 128)), protocol_fees1=str(uint(protocol[1], 128)), ticks=tick_fees)
    latest = dict(block_timestamp=uint(head[0], 32), tick_cumulative=str(signed(head[1], 56)),
                  seconds_per_liquidity_cumulative_x128=str(uint(head[2], 160)))
    oracle = dict(bank_unix_timestamp=block['timestamp_ms'] // 1000, observation_index=index,
                  observation_cardinality=cardinality, observation_cardinality_next=cardinality_next,
                  latest_observation=latest, ticks=tick_oracle)
    return dict(fee_protocol=uint(slot0[5], 32), swap_fees=fees, oracle=oracle)


def check_pancake_swap_state(prefix, token, case, reference, sources):
    response = read_http(prefix + '/baseline', token)
    require(response['status'] == 200 and response['body']['reference'] == reference,
            'PANCAKE_V3_SWAP_STATE_SNAPSHOT')
    pools = [row for row in response['body']['pools'] if row['pool_id'] == case.new_pool]
    require(len(pools) == 1 and pools[0]['protocol'] == 'pancake-v3', 'PANCAKE_V3_SWAP_STATE_SCOPE')
    state = pools[0]['v3']
    ticks = [row['tick'] for row in state['ticks']]
    witnessed = checked_reference(
        case, sources, lambda block_case, endpoint: pancake_swap_storage_reference(
            block_case, endpoint, ticks, reference['block'],
        ),
    )
    require(all(state.get(name) == value for name, value in witnessed.items()),
            'PANCAKE_V3_SWAP_STATE_WITNESS_MISMATCH')
    return dict(pool_id=case.new_pool, block=reference['block'], source_count=len(sources), **witnessed)


PANCAKE_V3_LEDGER_TOPICS = {
    '0x19b47279256b2a23a1665c810c8d55a1758940ee09377d4f8d26497a3577dc83': ('swap', 7),
    '0xbdbdb71d7860376ba52b25a5028beea23581364a40522f6bcfb86bb1f2dca633': ('flash', 4),
    '0x596b573906218d3411850b26a6b437d6c4522fdb43d2d2386263f86d50b8b151': ('collect', 2),
    '0xb3159fed3ddfba67bae294599eafe2d0ec98c08bb38e0e5fb87d33154b6e05aa': ('set_fee', 4),
}


def check_pancake_protocol_fee_transition(recorded, before, after):
    block = after['block']
    require(before['pool_id'] == after['pool_id'] and before['block']['hash'] == block['parent_hash']
            and before['block']['number_or_slot'] + 1 == block['number_or_slot'],
            'PANCAKE_V3_PROTOCOL_FEE_PARENT')
    pool = after['pool_id']

    def counters(state):
        return [int(state['swap_fees']['protocol_fees0']), int(state['swap_fees']['protocol_fees1'])]

    def halves(state):
        return [state['fee_protocol'] & 65535, state['fee_protocol'] >> 16]

    def replay(source):
        header = source[rpc_request_key('eth_getBlockByNumber', [hex(block['number_or_slot']), False])]
        require(header['hash'] == block['hash'], 'PANCAKE_V3_PROTOCOL_FEE_BLOCK')
        events = []
        for tx in header['transactions']:
            receipt = source[rpc_request_key('eth_getTransactionReceipt', [tx])]
            events.extend(log for log in receipt['logs'] if log['address'].lower() == pool
                          and log['topics'] and log['topics'][0] in PANCAKE_V3_LEDGER_TOPICS)
        events.sort(key=lambda event: int(event['logIndex'], 16))
        require(len(events) == len({event['logIndex'] for event in events}), 'PANCAKE_V3_PROTOCOL_FEE_LOG_INDEX')
        rate, total = halves(before), counters(before)
        counts = dict(swap=0, flash=0, collect=0, set_fee=0)
        for event in events:
            kind, size = PANCAKE_V3_LEDGER_TOPICS[event['topics'][0]]
            raw = bytes.fromhex(event['data'][2:])
            require(len(raw) == size * 32, f'PANCAKE_V3_PROTOCOL_FEE_EVENT_{kind.upper()}')
            words = [int.from_bytes(raw[offset:offset + 32], 'big') for offset in range(0, len(raw), 32)]
            counts[kind] += 1
            if kind == 'set_fee':
                require(words[:2] == rate and all(value == 0 or 1000 <= value <= 4000 for value in words[2:]),
                        'PANCAKE_V3_PROTOCOL_FEE_RATE')
                rate = words[2:]
            elif kind == 'collect':
                require(all(value <= prior for value, prior in zip(words, total, strict=True)),
                        'PANCAKE_V3_PROTOCOL_FEE_COLLECT')
                total = [prior - value for value, prior in zip(words, total, strict=True)]
            else:
                if kind == 'swap':
                    delta = words[-2:]
                    require(all(value < 1 << 128 for value in delta), 'PANCAKE_V3_PROTOCOL_FEE_SWAP')
                else:
                    # The original flash path multiplies in Solidity 0.7 and
                    # narrows the resulting fee to uint128 before the addition.
                    delta = [(paid * share % (1 << 256)) // 10000
                             for paid, share in zip(words[2:], rate, strict=True)]
                total = [(prior + value) % (1 << 128) for value, prior in zip(delta, total, strict=True)]
        require(total == counters(after) and rate == halves(after), 'PANCAKE_V3_PROTOCOL_FEE_TRANSITION')
        return counts

    witnesses = [replay(source) for source in recorded.values()]
    require(witnesses and all(value == witnesses[0] for value in witnesses), 'PANCAKE_V3_PROTOCOL_FEE_WITNESSES')
    return dict(block_hash=block['hash'], source_count=len(witnesses), events=witnesses[0])


def clone_v3_cross_dex_amounts(case, endpoint, static_token, reverse_input):
    quote_tag = hex(case.quote_height)
    quoter, _ = V3_QUOTERS[case.chain]
    static = case.static_pool

    def call(address, data):
        result = rpc(endpoint, 'eth_call', [dict(to=address, data=data), quote_tag])
        require(isinstance(result, str) and result.startswith('0x'), 'CLONE_V3_CONTRACT_RESULT')
        return result

    def check_block():
        header = rpc(endpoint, 'eth_getBlockByNumber', [quote_tag, False])
        require(header['number'] == quote_tag and header['hash'] == case.quote_hash,
                'CLONE_V3_BLOCK_CHANGED')

    def uni(amount, sell, buy, *, exact_out=False):
        selector = '0xbd21704a' if exact_out else '0xc6a5026a'
        data = f'{selector}{sell[2:].zfill(64)}{buy[2:].zfill(64)}{amount:064x}{fee:064x}{0:064x}'
        result = call(quoter, data)
        require(len(result) == 258 and int(result[:66], 16) > 0, 'UNISWAP_V3_QUOTER_AMOUNT')
        return int(result[:66], 16)

    check_block()
    require(call(quoter, '0xc45a0155') == '0x' + case.factory['address'][2:].zfill(64),
            'CLONE_V3_QUOTER_FACTORY')
    fee = int(call(case.new_pool, '0xddca3f43'), 16)
    require(0 < fee < 1_000_000, 'CLONE_V3_QUOTER_FEE')
    require(call(case.factory['address'], f'0x1698ee82{case.base_token[2:].zfill(64)}'
                f'{case.new_token[2:].zfill(64)}{fee:064x}') == '0x' + case.new_pool[2:].zfill(64),
            'CLONE_V3_QUOTER_POOL')
    if 'v2' in static:
        static_out, static_in = v2_pair_reference(call, static)
    else:
        def static_out(amount, sell):
            return pool_amount_out(call, static['id'], amount, sell)

        def static_in(output, sell, _upper):
            return volatile_required_input(call, static, output, sell)

        if uses_stable_curve(static):
            static_in = stable_input_reference(call, static)

    forward_mid = static_out(case.cross_dex_sell_amount, static_token)
    reverse_mid = uni(int(reverse_input), case.new_token, case.base_token)
    forward_target = uni(forward_mid, case.base_token, case.new_token)
    reverse_target = static_out(reverse_mid, case.base_token)
    forward_required = uni(forward_target, case.base_token, case.new_token, exact_out=True)
    reverse_required = static_in(reverse_target, case.base_token, reverse_mid)
    forward_in = static_in(forward_required, static_token, case.cross_dex_sell_amount)
    reverse_in = uni(reverse_required, case.new_token, case.base_token, exact_out=True)
    direct = v3_direct_amounts(case, uni)
    check_block()
    return (
        ((forward_mid, forward_target), (reverse_mid, reverse_target)),
        ((forward_target, forward_in, forward_required), (reverse_target, reverse_in, reverse_required)),
        direct,
    )


def pancake_cross_dex_amounts(case, endpoint, static_token, reverse_input):
    tag = hex(case.quote_height)
    router = '0x10ed43c718714eb63d5aa57b78b54704e256024e'
    quoter = '0xb048bbc1ee6b733fffcfb9e9cef7375518e25997'

    def call(address, data):
        return rpc(endpoint, 'eth_call', [dict(to=address, data=data), tag])

    def check_block():
        header = rpc(endpoint, 'eth_getBlockByNumber', [tag, False])
        require(header['number'] == tag and header['hash'] == case.quote_hash, 'PANCAKE_CROSS_DEX_BLOCK_CHANGED')

    def v2(amount, sell, buy, *, exact_out=False):
        args = f'{amount:064x}{64:064x}{2:064x}{sell[2:]:0>64}{buy[2:]:0>64}'
        selector = '0x1f00ca74' if exact_out else '0xd06ca61f'
        result = call(router, selector + args)
        require(len(result) == 258 and result[:130] == f'0x{32:064x}{2:064x}', 'PANCAKE_V2_ROUTER_RESULT')
        amount_in, amount_out = int(result[130:194], 16), int(result[194:], 16)
        require((amount_out if exact_out else amount_in) == amount and min(amount_in, amount_out) > 0,
                'PANCAKE_V2_ROUTER_AMOUNT')
        return amount_in if exact_out else amount_out

    def v3(amount, sell, buy, *, exact_out=False):
        selector = '0xbd21704a' if exact_out else '0xc6a5026a'
        result = call(quoter, f'{selector}{sell[2:]:0>64}{buy[2:]:0>64}{amount:064x}{fee:064x}{0:064x}')
        require(len(result) == 258 and int(result[:66], 16) > 0, 'PANCAKE_V3_QUOTER_RESULT')
        return int(result[:66], 16)

    check_block()
    require(call(router, '0xc45a0155') == '0x' + PANCAKE_V2_FACTORY[2:].zfill(64), 'PANCAKE_V2_ROUTER_FACTORY')
    require(call(PANCAKE_V2_FACTORY, f'0xe6a43905{static_token[2:]:0>64}{case.base_token[2:]:0>64}')
            == '0x' + case.static_pool['id'][2:].zfill(64), 'PANCAKE_V2_ROUTER_POOL')
    require(call(quoter, '0xc45a0155') == '0x' + case.factory['address'][2:].zfill(64), 'PANCAKE_V3_QUOTER_FACTORY')
    fee = int(call(case.new_pool, '0xddca3f43'), 16)
    require(0 < fee < 1_000_000, 'PANCAKE_V3_QUOTER_FEE')
    require(call(case.factory['address'], f'0x1698ee82{case.base_token[2:]:0>64}{case.new_token[2:]:0>64}{fee:064x}')
            == '0x' + case.new_pool[2:].zfill(64), 'PANCAKE_V3_QUOTER_POOL')
    forward_mid = v2(case.cross_dex_sell_amount, static_token, case.base_token)
    reverse_mid = v3(int(reverse_input), case.new_token, case.base_token)
    forward_target = v3(forward_mid, case.base_token, case.new_token)
    reverse_target = v2(reverse_mid, case.base_token, static_token)
    forward_required = v3(forward_target, case.base_token, case.new_token, exact_out=True)
    reverse_required = v2(reverse_target, case.base_token, static_token, exact_out=True)
    forward_in = v2(forward_required, static_token, case.base_token, exact_out=True)
    reverse_in = v3(reverse_required, case.new_token, case.base_token, exact_out=True)
    direct = v3_direct_amounts(case, v3)
    check_block()
    return (
        ((forward_mid, forward_target), (reverse_mid, reverse_target)),
        ((forward_target, forward_in, forward_required), (reverse_target, reverse_in, reverse_required)),
        direct,
    )


def check_cross_dex(router, token, case, snapshot, amounts, static_token, reverse_input):
    routes = [case.static_pool['id'], case.new_pool]
    forward_input = str(case.cross_dex_sell_amount)
    (forward_mid, forward_out), (reverse_mid, reverse_out) = amounts
    limited = exact_in(router, token, case, static_token, case.new_token, forward_input, 1)
    require(limited['status'] == 404 and limited['body']['error'] == 'NO_ROUTE', 'CROSS_DEX_HOP_LIMIT')
    first = quote(router, token, case, static_token, case.base_token, forward_input, str(forward_mid), routes[:1])
    last = quote(router, token, case, case.new_token, case.base_token, reverse_input, str(reverse_mid))
    forward = quote(router, token, case, static_token, case.new_token, forward_input, str(forward_out), routes,
                    intermediate=(case.base_token, forward_mid))
    reverse = quote(router, token, case, case.new_token, static_token, reverse_input, str(reverse_out), routes[::-1],
                    intermediate=(case.base_token, reverse_mid))
    require(all(quote_result['snapshotRef'] == snapshot for quote_result in (first, last, forward, reverse)),
            'CROSS_DEX_SNAPSHOT_CHANGED')
    return dict(forward=forward, reverse=reverse, one_hop=limited,
                contract_intermediate_amounts=[str(forward_mid), str(reverse_mid)])


def slipstream_reference(case, endpoint, *, spacing=200):
    tag = hex(case.quote_height)
    quoter = '0x254cf9e1e6e233aa1ac962cb9b05b2cfeaae15b0'

    def read(method, params):
        for attempt, delay in enumerate((0.5, 1, 2, 0)):
            try:
                return rpc(endpoint, method, params)
            except ValueError as error:
                if attempt == 3 or 'returned error: 429' not in str(error):
                    raise
                time.sleep(delay)

    def call(address, data):
        return read('eth_call', [dict(to=address, data=data, **{'from': SLIPSTREAM_ORIGIN}), tag])

    def check_block():
        require(read('eth_getBlockByNumber', [tag, False])['hash'] == case.quote_hash,
                'SLIPSTREAM_REFERENCE_BLOCK_CHANGED')

    def amount(selector, sell, buy, value):
        encoded = f'{selector}{sell[2:].zfill(64)}{buy[2:].zfill(64)}{value:064x}{spacing:064x}{0:064x}'
        result = call(quoter, encoded)
        require(isinstance(result, str) and len(result) == 258 and int(result[:66], 16) > 0,
                'SLIPSTREAM_REFERENCE_AMOUNT')
        return int(result[:66], 16)

    check_block()
    require(call(quoter, '0xc45a0155') == '0x' + SLIPSTREAM_FACTORY[2:].zfill(64),
            'SLIPSTREAM_QUOTER_FACTORY')
    require(call(SLIPSTREAM_FACTORY, f'0x28af8d0b{case.new_token[2:].zfill(64)}'
                 f'{case.base_token[2:].zfill(64)}{spacing:064x}') == '0x' + case.new_pool[2:].zfill(64),
            'SLIPSTREAM_QUOTER_POOL')
    forward = amount('0x9e7defe6', case.base_token, case.new_token, int(case.sell_amount))
    reverse = amount('0x9e7defe6', case.new_token, case.base_token, forward)
    exact_out = (amount('0xfa6af908', case.base_token, case.new_token, forward),
                 amount('0xfa6af908', case.new_token, case.base_token, reverse))
    if case.cross_dex_sell_amount is None:
        check_block()
        return str(forward), str(reverse), tuple(map(str, exact_out))
    static = case.static_pool
    forward_mid = pool_amount_out(call, static['id'], case.cross_dex_sell_amount, static['token1'])
    mixed = ((forward_mid, amount('0x9e7defe6', case.base_token, case.new_token, forward_mid)),
             (reverse, pool_amount_out(call, static['id'], reverse, case.base_token)))
    forward_target, reverse_target = mixed[0][1], mixed[1][1]
    forward_required = amount('0xfa6af908', case.base_token, case.new_token, forward_target)
    reverse_required = volatile_required_input(call, static, reverse_target, case.base_token)
    mixed_exact_out = (
        (forward_target, volatile_required_input(call, static, forward_required, static['token1']), forward_required),
        (reverse_target, amount('0xfa6af908', case.new_token, case.base_token, reverse_required), reverse_required),
    )
    check_block()
    return str(forward), str(reverse), tuple(map(str, exact_out)), mixed, mixed_exact_out


def run_slipstream_proof_window(out, parser_binary, router_binary, proof_rpc, proof_rpc_block_number, restart_owner):
    base = CASES['slipstream']
    last = 65037274
    hashes = {
        65037272: '0x4f8e35fb789e249c80adce9c7a7a0e8319dbb78d4f1fd249fb96e96f8038629c',
        65037273: '0x6d57e2df145a71aef368fb485ca4368ef8c5aa91fcddce1b4bc1ef62f8389797',
        last: '0x7e26dd5f449c3284c3f636329c912b26bf4d686f004bada7116857d0292951dc',
    }
    first = min(hashes)
    usdc = '0x833589fcd6edb6e08f4c7c32d4f71b54bda02913'
    factory = base.factory
    fees = factory['slipstream']
    pool = dict(id='0xb2cc224c1c9fee385f8ad6a55b4d94e92359dc59', protocol='aerodrome-slipstream-context',
                token0=OP_STACK_WETH, token1=usdc, fee_numerator=0, fee_denominator=1000000,
                slipstream_context=dict(expected_code_sha256=factory['pool_code_sha256'],
                    expected_implementation=factory['pool_implementation'],
                    expected_implementation_code_sha256=factory['pool_implementation_code_sha256'],
                    expected_factory=factory['address'], expected_factory_code_sha256=factory['factory_code_sha256'],
                    expected_voter=fees['voter'],
                    expected_voter_code_sha256='621bb8e29a36ec7d8319e019a2ec47de06fee83e332465a893bd0b34955dff74',
                    expected_token0_code_sha256=fees['token_code_sha256'][OP_STACK_WETH],
                    expected_token1_code_sha256='98d785fcb1bf847f287adc2310759fd94cc13e754b974bc72131382e8266f607',
                    token_policy='standard', origins=fees['origins'], swap_fee_module=fees['swap_fee_module'],
                    unstaked_fee_module=fees['unstaked_fee_module'], tick_word_radius=0,
                    max_initialized_ticks=256, max_steps=8192, max_observations=4096))
    case = replace(base, probe_height=first, quote_height=last, quote_hash=hashes[last],
                   prefetch_bulk_receipts=(True, True), new_pool=pool['id'], new_token=usdc,
                   cross_dex_sell_amount=None)
    captured = prefetch_receipts(case)
    for height, block_hash in hashes.items():
        key = rpc_request_key('eth_getBlockByNumber', [hex(height), False])
        for source in case.sources:
            block = captured[source][key]
            require(block['hash'] == block_hash and (height == first or block['parentHash'] == hashes[height - 1]),
                    'SLIPSTREAM_PROOF_WINDOW_HEADER')

    token = secrets.token_urlsafe(32)
    parser_port, router_port = free_port(), free_port()
    parser, router = f'http://127.0.0.1:{parser_port}', f'http://127.0.0.1:{router_port}'
    auth = dict(key=case.chain, owner_service='chain-parser-go', assignment_version=1,
                genesis_hash=case.genesis, confirmation_tag='finalized', auto_reorg_window=8)
    head = first
    records = []
    with ExitStack() as stack:
        readers = [proxy(stack, source, lambda: head, captured[source]) for source in case.sources]
        parser_cfg = config_for('chain-parser-go', out / 'parser', token, parser_port)
        parser_cfg['history']['enabled'] = False
        parser_cfg['journal'].update(poll_interval_ms=1000, request_timeout_ms=60000)
        chain = dict(auth, rpc_urls=readers, pools=[pool], slipstream_journal=True, slipstream_state_proof=True,
                     block_integrity='known-evm-native-commitments-v2', receipts_mode='bulk-auto',
                     native_proof=dict(max_bytes=64 << 20, max_headers=128, max_window_blocks=8,
                                       max_transactions=4096, max_lookahead=32))
        parser_cfg['chains'] = [chain]
        configure_proof_rpc(stack, chain, proof_rpc, lambda: head, proof_rpc_block_number, 256)
        owner = start(stack, 'chain-parser-go', parser_cfg, out / 'parser', parser_binary)
        wait(owner, parser + '/health/ready', token, lambda _: True, timeout=250)
        router_cfg = config_for('dex-router', out / 'router', token, router_port)
        router_cfg['chains'] = [dict(auth, rpc_urls=[], pools=[])]
        router_cfg['journal'].update(source_urls=[parser], source_auth_tokens={parser: token})
        route_process = start(stack, 'dex-router', router_cfg, out / 'router', router_binary)

        def quote_block(pinned):
            options = wait(route_process, router + '/v1/quote-options', token, lambda value:
                any(c.get('ready') and c['snapshotRef']['block']['hash'] == pinned.quote_hash
                    for c in value.get('chains', [])), timeout=250)
            ref = next(c['snapshotRef'] for c in options['chains'] if c['chainKey'] == case.chain)
            forward, reverse, exact_out = checked_reference(pinned, case.sources,
                lambda at, endpoint: slipstream_reference(at, endpoint, spacing=100))
            exact_in = [
                quote(router, token, pinned, case.base_token, usdc, case.sell_amount, forward),
                quote(router, token, pinned, usdc, case.base_token, forward, reverse),
            ]
            require(all(row['snapshotRef'] == ref for row in exact_in), 'SLIPSTREAM_PROOF_WINDOW_SNAPSHOT')
            return dict(snapshot=ref, exact_in=exact_in,
                        exact_out=check_direct_exact_out(router, token, pinned, ref, forward, reverse, exact_out))

        for height, block_hash in hashes.items():
            head = height
            pinned = replace(case, quote_height=height, quote_hash=block_hash)
            check = quote_block(pinned)
            ref = check['snapshot']
            if records:
                previous = records[-1]['snapshot']
                require(ref['online_generation'] == previous['online_generation']
                        and ref['journal_seq'] == previous['journal_seq'] + 1
                        and ref['block']['parent_hash'] == previous['block']['hash'], 'SLIPSTREAM_PROOF_WINDOW_CURSOR')
                endpoint = f"{parser}/internal/chains/{case.chain}/journal?after={previous['journal_seq']}"
                journal = read_http(endpoint, token)
                require(journal['status'] == 200 and len(journal['body']) == 1, 'SLIPSTREAM_PROOF_WINDOW_JOURNAL')
                delta = journal['body'][0]
                require(delta['reference'] == ref, 'SLIPSTREAM_PROOF_WINDOW_JOURNAL_SNAPSHOT')
                if height == 65037273:
                    batch = delta['normalized_facts']
                    require(fact_decoder_base(batch['decoder_version']) == 'base-slipstream-swaps/1' and any(
                        b['block'] == ref['block'] and any(
                            s['pool_id'] == pool['id'] and s['tx_hash'] == '0xf33bf9c3caca3af44d058b873a4d08b96b3f7106d684a065cf0a2ddcdd95699b'
                            and s['tx_index'] == 20 and s['log_index'] == 120 and s['amount1_in'] == '223755488'
                            and s['amount0_out'] == '133748815117474026' for s in b['swaps']) for b in batch['blocks']),
                        'SLIPSTREAM_PROOF_WINDOW_SWAP')
                    check['facts'] = batch
            records.append(check)
        restarted = None
        if restart_owner:
            stop(owner)
            wait(route_process, router + '/v1/quote-options', token,
                 lambda value: not any(c.get('ready') for c in value.get('chains', [])), timeout=60)
            owner = start(stack, 'chain-parser-go', parser_cfg, out / 'parser', parser_binary)
            restarted = quote_block(replace(case, quote_height=last, quote_hash=hashes[last]))
            require(restarted['snapshot']['online_generation'] > records[-1]['snapshot']['online_generation'],
                    'SLIPSTREAM_PROOF_WINDOW_RESTART_FENCE')
    (out / 'report.json').write_text(json.dumps(dict(snapshots=records, restart=restarted,
        slipstream_state_proof=True, proof_rpc_block_number=proof_rpc_block_number), indent=2) + '\n')


def check_exact_out(router, token, case, snapshot, checks):
    reports = []
    for sell, buy, amounts, path in checks:
        required, *_, target = amounts
        body = dict(chainKey=case.chain, kind='EXACT_OUT', sellToken=sell, buyToken=buy, buyAmount=str(target),
                    maxSellAmount=str(int(required) * 2), slippageBps=50, verification='FAST',
                    constraints=dict(maxHops=len(path)))
        url = router + '/v1/quote-exact-out'
        response = read_http(url, token, body)
        require(response['status'] == 200, f'FACTORY_EXACT_OUT_FAILED {sell} -> {buy}: {str(response)[:500]}')
        result = response['body']
        paths = [[edge['pool_id'] for edge in route['edges']] for route in result['routes']]
        require(result['estimateOnly'] and result['snapshotRef'] == snapshot and paths == [path]
                and result['routes'][0]['amounts'] == list(map(str, amounts))
                and (len(path) == 1 or result['routes'][0]['factory'] == '')
                and result['buyAmount'] == str(target) and result['requiredSellAmount'] == str(required),
                f'FACTORY_EXACT_OUT_AMOUNT_OR_SNAPSHOT_MISMATCH: expected {amounts}, '
                f'got {[route["amounts"] for route in result["routes"]]}')
        route = result['routes'][0]
        delivered = int(route['amount_out'])
        require(route['tokens'][0] == sell and route['tokens'][-1] == buy
                and route['amount_in'] == str(required)
                and delivered >= int(target)
                and result['grossBuyAmount'] == str(delivered)
                and result['outputSurplus'] == str(delivered - int(target)),
                'FACTORY_EXACT_OUT_ROUTE_CONSERVATION')
        if 'inputBudget' in result:
            require(result['inputBudget'] == result['maxSellAmount'] == body['maxSellAmount']
                    and result['unusedInputBudget'] == str(int(body['maxSellAmount']) - int(required))
                    and result['refund'] == '0', 'FACTORY_EXACT_OUT_INPUT_BUDGET')
        if len(path) > 1:
            one_hop = read_http(url, token, dict(body, constraints=dict(maxHops=1)))
            require(one_hop['status'] == 404 and one_hop['body']['error'] == 'NO_ROUTE',
                    'FACTORY_EXACT_OUT_ONE_HOP_ACCEPTED')
        reports.append(result)
    return reports


def check_cross_dex_exact_out(router, token, case, snapshot, amounts, static_token):
    (forward_target, forward_in, forward_mid), (reverse_target, reverse_in, reverse_mid) = amounts
    path = [case.static_pool['id'], case.new_pool]
    return check_exact_out(router, token, case, snapshot, (
        (static_token, case.new_token, (forward_in, forward_mid, forward_target), path),
        (case.new_token, static_token, (reverse_in, reverse_mid, reverse_target), path[::-1]),
    ))


def check_direct_exact_out(router, token, case, snapshot, forward, reverse, exact_out):
    direct_path = [case.new_pool]
    return check_exact_out(router, token, case, snapshot, (
        (case.base_token, case.new_token, (exact_out[0], forward), direct_path),
        (case.new_token, case.base_token, (exact_out[1], reverse), direct_path),
    ))


def lfj_amount(call, pool, amount, swap_for_y, *, exact_out=False):
    selector = '0xabcd7830' if exact_out else '0xe77366f8'
    response = call(pool, f'{selector}{amount:064x}{int(swap_for_y):064x}')
    require(isinstance(response, str) and response.startswith('0x') and len(response) == 194, 'LFJ_REFERENCE_RESULT')
    first, second = int(response[2:66], 16), int(response[66:130], 16)
    amount, remainder = (first, second) if exact_out else (second, first)
    require(amount > 0 and remainder == 0, 'LFJ_REFERENCE_LIQUIDITY')
    return amount


def lfj_reference(endpoint, case, mixed, *, include_direct=False):
    tag = hex(case.quote_height)
    anchor = dict(blockHash=case.quote_hash, requireCanonical=True)

    def read(method, params):
        for attempt in range(3):
            try:
                return rpc(endpoint, method, params)
            except ValueError as exc:
                transient = ('curl: (28)' in str(exc) or 'URL returned error: 429' in str(exc))
                if not transient or attempt == 2:
                    raise
                time.sleep(attempt + 1)

    def check_block():
        require(read('eth_getBlockByNumber', [tag, False])['hash'] == case.quote_hash,
                'LFJ_REFERENCE_HASH')

    check_block()

    def call(pool, data):
        return read('eth_call', [dict(to=pool, data=data), anchor])

    tokens = ((case.new_token, case.base_token) if case.lfj_quote_inputs else (LFJ_POOL['token0'], LFJ_POOL['token1']))
    pool = case.new_pool
    if mixed:
        usdt, usdc = case.static_pool['token0'], case.static_pool['token1']
        require(usdc == tokens[1], 'LFJ_V3_SHARED_TOKEN')
        factory = case.static_pool['v3']['expected_factory']
        quoter, _ = V3_QUOTERS[case.chain]
        fee = case.static_pool['fee_numerator']
        v3 = case.static_pool['id']
        pool_address = call(factory, f'0x1698ee82{usdt[2:].zfill(64)}{usdc[2:].zfill(64)}{fee:064x}')
        require(pool_address == '0x' + v3[2:].zfill(64)
                and call(quoter, '0xc45a0155') == '0x' + factory[2:].zfill(64), 'LFJ_V3_REFERENCE_FACTORY')

        def uni(amount, sell, buy, *, exact_out=False):
            selector = '0xbd21704a' if exact_out else '0xc6a5026a'
            data = f'{selector}{sell[2:].zfill(64)}{buy[2:].zfill(64)}{amount:064x}{fee:064x}{0:064x}'
            result = read('eth_call', [dict(to=quoter, data=data), tag])
            require(isinstance(result, str) and result.startswith('0x') and len(result) == 258
                    and int(result[2:66], 16) > 0, 'LFJ_V3_REFERENCE_AMOUNT')
            return int(result[2:66], 16)

        forward_input, reverse_input = case.lfj_quote_inputs or (10**16, 10**5)
        forward_leg = lfj_amount(call, pool, forward_input, True)
        reverse_leg = uni(reverse_input, usdt, usdc)
        forward_output = uni(forward_leg, usdc, usdt)
        reverse_output = lfj_amount(call, pool, reverse_leg, False)
        forward_mid = uni(forward_output, usdc, usdt, exact_out=True)
        reverse_mid = lfj_amount(call, pool, reverse_output, False, exact_out=True)
        forward_required = lfj_amount(call, pool, forward_mid, True, exact_out=True)
        reverse_required = uni(reverse_mid, usdt, usdc, exact_out=True)
        # This sample has exact intermediate and final delivery at the targets.
        require(lfj_amount(call, pool, forward_required, True) == forward_mid
                and lfj_amount(call, pool, reverse_mid, False) == reverse_output, 'LFJ_V3_REFERENCE_SURPLUS')
        references = (
            (tokens[0], usdt, (forward_input, forward_leg, forward_output),
             (forward_required, forward_mid, forward_output), [pool, v3]),
            (usdt, tokens[0], (reverse_input, reverse_leg, reverse_output),
             (reverse_required, reverse_mid, reverse_output), [v3, pool]),
        )
        if include_direct:
            lfj_required = lfj_amount(call, pool, forward_leg, True, exact_out=True)
            v3_required = uni(reverse_leg, usdt, usdc, exact_out=True)
            references += (
                (*tokens, (forward_input, forward_leg), (lfj_required, forward_leg), [pool]),
                (*tokens[::-1], (reverse_leg, reverse_output), (reverse_mid, reverse_output), [pool]),
                (usdc, usdt, (forward_leg, forward_output), (forward_mid, forward_output), [v3]),
                (usdt, usdc, (reverse_input, reverse_leg), (v3_required, reverse_leg), [v3]),
            )
        check_block()
        return references

    amounts = []
    for (sell, buy), (amount, swap_for_y) in zip((tokens, tokens[::-1]), ((10**17, True), (10**6, False))):
        output = lfj_amount(call, pool, amount, swap_for_y)
        required = lfj_amount(call, pool, output, swap_for_y, exact_out=True)
        amounts.append((sell, buy, (amount, output), (required, output), [LFJ_POOL['id']]))
    return amounts


def lfj_recorded_state(path, block_hash, *, digest=None):
    require(0 < path.stat().st_size <= 16 << 20, 'LFJ_REPLAY_SIZE')
    anchor = dict(blockHash=block_hash, requireCanonical=True)
    recorded = {}
    with path.open('rb') as file:
        for line in file:
            if digest is not None:
                digest.update(line)
            row = json.loads(line, object_pairs_hook=unique_json_pairs)
            require(isinstance(row, dict) and row.get('method') in LFJ_STATE_METHODS
                    and isinstance(row.get('params'), list) and row['params']
                    and row['params'][-1] == anchor and row['params'][-1]['requireCanonical'] is True
                    and isinstance(row.get('result'), str)
                    and row['result'].startswith('0x'), 'LFJ_REPLAY_STATE')
            key = rpc_request_key(row['method'], row['params'])
            require(recorded.setdefault(key, row['result']) == row['result'], 'LFJ_REPLAY_DISAGREEMENT')
    return recorded


def check_lfj_quotes(router, token, case, references):
    quotes, orders = [], []
    for sell, buy, exact_in_amounts, exact_out_amounts, path in references:
        amount, *_, output = map(str, exact_in_amounts)
        intermediate = (case.static_pool['token1'], exact_in_amounts[1]) if len(path) > 1 else None
        result = quote(router, token, case, sell, buy, amount, output, path, intermediate=intermediate)
        if len(path) > 1:
            first = quote(router, token, case, sell, case.static_pool['token1'], amount,
                          str(exact_in_amounts[1]), path[:1])
            require(first['snapshotRef'] == result['snapshotRef'], 'LFJ_V3_EXACT_IN_INTERMEDIATE_SNAPSHOT')
            rejected = exact_in(router, token, case, sell, buy, amount, 1)
            require(rejected['status'] == 404 and rejected['body']['error'] == 'NO_ROUTE', 'LFJ_V3_ONE_HOP_ACCEPTED')
        quotes.append(result)
        orders.append((sell, buy, exact_out_amounts, path))
    snapshot = quotes[0]['snapshotRef']
    require(all(result['snapshotRef'] == snapshot for result in quotes)
            and snapshot['block']['hash'] == case.quote_hash,
            'LFJ_QUOTE_SNAPSHOT_CHANGED')
    return dict(exact_in=quotes, exact_out=check_exact_out(router, token, case, snapshot, orders))


LFJ_SWAP_TOPIC = '0xad7d6f97abf51ce18e17a38f4d70e975be9c0708474987bb3e26ad21bd93ca70'


def decode_lfj_logs(logs, chain, pool, token0, token1):
    result = []
    for log in logs:
        require(log['address'] == pool and log['topics'][0] == LFJ_SWAP_TOPIC and not log.get('removed', False),
                'LFJ_WINDOW_LOG_SCOPE')
        data = bytes.fromhex(log['data'][2:])
        require(len(data) == 192 and data[:29] == bytes(29) and data[96:125] == bytes(29), 'LFJ_WINDOW_LOG_LAYOUT')
        amount = lambda start: int.from_bytes(data[start:start + 16], 'big')
        block, tx, index = (int(log[key], 16) for key in ('blockNumber', 'transactionIndex', 'logIndex'))
        result.append((block, dict(event_id=f"{chain}/{log['blockHash']}/{tx}/{index}",
                                   tx_hash=log['transactionHash'], tx_index=tx, log_index=index, pool_id=pool,
                                   token0=token0, token1=token1,
                                   lfj_bin_id=int.from_bytes(data[:32], 'big'),
                                   amount0_in=str(amount(48) + amount(176)), amount1_in=str(amount(32) + amount(160)),
                                   amount0_out=str(amount(80)), amount1_out=str(amount(64)))))
    return result


def lfj_window_swaps(endpoint, case, first):
    pool = LFJ_POOL['id']
    logs = rpc(endpoint, 'eth_getLogs', [dict(address=pool, topics=[LFJ_SWAP_TOPIC],
                                             fromBlock=hex(first), toBlock=hex(case.quote_height))])
    return decode_lfj_logs(logs, case.chain, pool, LFJ_POOL['token0'], LFJ_POOL['token1'])


def run_lfj_quote(out, parser_binary, router_binary, replay_path=None, *, mixed=False, settled=False,
                  lfj_v21_state_proof=False, proof_rpc=None, proof_rpc_block_number=False, proof_rpc_storage_batch_size=0):
    case = replace(CASES['avalanche'], new_pool=LFJ_POOL['id'])
    pools = [LFJ_POOL]
    tree_replay = not mixed and not settled and os.environ.get('XONE_LFJ_BIN_TREE') == '1'
    if tree_replay:
        require(replay_path is not None, 'LFJ_TREE_REPLAY_REQUIRED')
        case = replace(case, sources=LFJ_TREE_SOURCES)
    if settled or tree_replay or os.environ.get('XONE_LFJ_BIN_MULTICALL') == '1':
        pools[0] = dict(LFJ_POOL, lfj=dict(LFJ_POOL['lfj'], bin_read_multicall=True,
                                          bin_read_tree=settled or tree_replay))
    if mixed:
        case = replace(case,
                       sources=('https://avalanche-mainnet.gateway.tenderly.co', case.sources[1]),
                       quote_height=33000000, quote_hash='0xbb88edda33c3cbb82b5e6d48b844ccd20e8ce80d854bcc7cf41279ebe103765f',
                       static_pool=AVALANCHE_USDT_USDC)
        pools.append(case.static_pool)
    elif settled:
        height, _, block_hash = LFJ_SETTLED_WINDOW[0]
        case = replace(case, sources=('https://api.avax.network/ext/bc/C/rpc',
                                      'https://avalanche-c-chain-rpc.publicnode.com'),
                       quote_height=height, quote_hash=block_hash)
    else:
        case = replace(case, quote_height=LFJ_LIQUIDITY_BLOCK, quote_hash=LFJ_LIQUIDITY_HASH)
    quote_sources = (case.sources[0], 'https://avalanche-mainnet.gateway.tenderly.co') if settled else case.sources
    replay_digest = hashlib.sha256()
    recorded = lfj_recorded_state(replay_path, case.quote_hash, digest=replay_digest) if replay_path else None
    if recorded is not None and not mixed and not settled:
        # Only the indexed reader requests this implementation's TreeUint24 root.
        # Detect an omitted mode switch before the legacy proxy can fetch live state.
        root = rpc_request_key('eth_getStorageAt', [
            LFJ_POOL['id'], '0x8', dict(blockHash=case.quote_hash, requireCanonical=True)])
        require((root in recorded) == tree_replay, 'LFJ_TREE_REPLAY_MODE_MISMATCH')
    reference = checked_reference(case, quote_sources, lambda block, endpoint: lfj_reference(endpoint, block, mixed))
    token = secrets.token_urlsafe(32)
    parser_port, router_port = free_port(), free_port()
    parser, router = f'http://127.0.0.1:{parser_port}', f'http://127.0.0.1:{router_port}'
    base = dict(key=case.chain, owner_service='chain-parser-go', assignment_version=1,
                genesis_hash=case.genesis, confirmation_tag='finalized' if settled else 'safe', auto_reorg_window=8)
    # Both parser transports must use the same retained state on failover.
    # The contract amounts above are independently read from both live RPCs.
    recorded_sources = dict.fromkeys(case.sources, recorded) if tree_replay else {case.sources[0]: recorded}
    missing = threading.Event() if tree_replay else None
    head = case.quote_height
    if settled:
        head = LFJ_SETTLED_WINDOW[0][1]
        receipt_case = replace(case, probe_height=98608156, quote_height=LFJ_SETTLED_WINDOW[-1][1],
                               prefetch_bulk_receipts=(False, True))
        recorded_sources = prefetch_receipts(receipt_case)
    with ExitStack() as stack:
        readers = [proxy(stack, endpoint, lambda: head, recorded_sources.get(endpoint),
                         offline_methods=LFJ_STATE_METHODS if tree_replay else (), offline_miss=missing)
                   for endpoint in case.sources]
        parser_cfg = config_for('chain-parser-go', out / 'parser', token, parser_port)
        parser_cfg['history']['enabled'] = False
        parser_cfg['journal'].update(poll_interval_ms=5000, request_timeout_ms=60000)
        parser_cfg['chains'] = [dict(base, rpc_urls=readers, pools=pools)]
        if settled:
            parser_cfg['chains'][0].update(
                block_integrity='known-evm-native-commitments-v2', lfj_v21_journal=True, receipts_mode='per-tx',
                native_proof=dict(max_bytes=64 << 20, max_headers=64, max_window_blocks=16,
                                  max_transactions=4096, max_lookahead=32),
                rpc_retry=dict(max_attempts=4, base_backoff_ms=250, max_backoff_ms=1200, attempt_timeout_ms=7000),
            )
        if lfj_v21_state_proof:
            parser_cfg['chains'][0]['lfj_v21_state_proof'] = True
            configure_proof_rpc(stack, parser_cfg['chains'][0], proof_rpc, lambda: head, proof_rpc_block_number,
                                proof_rpc_storage_batch_size)
        started = time.monotonic()
        owner = start(stack, 'chain-parser-go', parser_cfg, out / 'parser', parser_binary)
        wait(owner, parser + '/health/ready', token, lambda _: True, timeout=90)
        startup_seconds = round(time.monotonic() - started, 3)
        router_cfg = config_for('dex-router', out / 'router', token, router_port)
        router_cfg['chains'] = [dict(base, rpc_urls=[], pools=[])]
        router_cfg['journal'].update(source_urls=[parser], source_auth_tokens={parser: token})
        router_process = start(stack, 'dex-router', router_cfg, out / 'router', router_binary)
        wait(router_process, router + '/v1/quote-options', token, lambda state:
             any(chain.get('ready') and chain['snapshotRef']['block']['hash'] == case.quote_hash
                 for chain in state.get('chains', [])), timeout=180)
        quotes = check_lfj_quotes(router, token, case, reference)
        report = dict(block=case.quote_height, **quotes,
                      quote_reference_source_count=len(quote_sources), recorded_state_calls=len(recorded or {}))
        if tree_replay:
            require(not missing.is_set(), 'LFJ_TREE_REPLAY_MISS')
            report.update(bin_read_tree=True, bin_read_multicall=True, recorded_state_source_count=1,
                          recorded_state_sha256=replay_digest.hexdigest(), startup_seconds=startup_seconds,
                          quote_reference_hosts_sha256=factory_source_hosts(quote_sources))
        if lfj_v21_state_proof:
            report['lfj_v21_state_proof'] = True
            report['dedicated_proof_rpc'] = bool(proof_rpc)
            report['proof_rpc_block_number'] = proof_rpc_block_number
        if settled:
            report.update(startup_seconds=startup_seconds, successors=[])
            previous = quotes['exact_in'][0]['snapshotRef']
            for execution, finalized, block_hash in LFJ_SETTLED_WINDOW[1:]:
                successor = replace(case, quote_height=execution, quote_hash=block_hash)
                first = previous['block']['number_or_slot'] + 1
                reference = checked_reference(successor, quote_sources, lambda block, endpoint: lfj_reference(endpoint, block, False))
                expected_swaps = checked_reference(successor, quote_sources,
                                                   lambda block, endpoint: lfj_window_swaps(endpoint, block, first))
                started = time.monotonic()
                head = finalized
                wait(router_process, router + '/v1/quote-options', token, lambda state:
                     any(chain.get('ready') and chain['snapshotRef']['block']['hash'] == block_hash
                         for chain in state.get('chains', [])), timeout=140)
                ready_seconds = round(time.monotonic() - started, 3)
                current_quotes = check_lfj_quotes(router, token, successor, reference)
                current = current_quotes['exact_in'][0]['snapshotRef']
                reply = read_http(f"{parser}/internal/chains/{case.chain}/journal?after={previous['journal_seq']}", token)
                require(reply['status'] == 200 and len(reply['body']) == 1
                        and reply['body'][0]['reference'] == current and current['journal_seq'] == previous['journal_seq'] + 1
                        and current['online_generation'] == previous['online_generation'], 'LFJ_WINDOW_CURSOR')
                record, = reply['body']
                batch = record['normalized_facts']
                pool, = record['pools']
                require(pool['pool_id'] == LFJ_POOL['id'] and len(pool['lfj']['bins']) == 1209, 'LFJ_WINDOW_POOL')
                require(fact_decoder_base(batch['decoder_version']) == 'avalanche-lfj-v21-settled-swaps/2'
                        and [b['block']['number_or_slot'] for b in batch['blocks']] == list(range(first, execution + 1))
                        and [(b['block']['number_or_slot'], swap) for b in batch['blocks'] for swap in b['swaps']] == expected_swaps,
                        'LFJ_WINDOW_FACTS')
                if execution == LFJ_SETTLED_WINDOW[-1][0]:
                    require([f['log_index'] for _, f in expected_swaps] == [36, 37, 38], 'LFJ_WINDOW_SWAP_BINS')
                report['successors'].append(dict(snapshot=current, facts=batch, ready_seconds=ready_seconds,
                                                 initialized_bins=len(pool['lfj']['bins']), **current_quotes))
                previous = current
        write_window_report(out, report)


def checked_reference(case, sources, reference):
    with ThreadPoolExecutor(max_workers=len(sources)) as workers:
        witnesses = list(workers.map(lambda endpoint: reference(case, endpoint), sources))
    require(witnesses and all(value == witnesses[0] for value in witnesses),
            f'CROSS_DEX_PROVIDER_DISAGREEMENT at {case.quote_height}')
    return witnesses[0]


@dataclass(frozen=True)
class V2Window:
    case: FactoryCase
    quote_sources: tuple[str, str]
    witness: str
    swap_heights: tuple[int, ...]
    decoder: str = 'uniswap-v2/1'


V2_WINDOWS = {
    'polygon-uniswap-v2-window': V2Window(
        replace(CASES['polygon'], probe_height=98331503, quote_height=98331511,
                probe_hash='0x811215ace2e93a1123b380a36b8d800f609c7ac4c14a9031e6c27fe81fc75337',
                quote_hash='0xbe44e298e4c85f87651eab41d847ac43aab277e4b1a51ba981c763d6a4be6ad3',
                prefetch_bulk_receipts=(True, True)),
        CASES['polygon'].sources, 'https://polygon-bor-rpc.publicnode.com', (98331506,),
    ),
    'polygon-quickswap-v2-window': V2Window(
        replace(CASES['polygon'], probe_height=98330705, quote_height=98330709,
                probe_hash='0x1b0bbbc1e1332ced1c8a46a7f2cba51d0e86d2f801a8cc5bf6dc7b5f0e8be956',
                quote_hash='0x6a671b89be1a88f6384adfc2f24220075f5e23eb7b937e28eac134f066dddf15',
                static_pool=dict(CASES['polygon'].static_pool,
                                 id='0x6d9e8dbb2779853db00418d4dcf96f3987cfc9d2',
                                 v2=dict(expected_factory='0x5757371414417b8c6caad45baef941abc7d3ab32',
                                         expected_code_sha256=UNISWAP_V2_PAIR_CODE)),
                prefetch_bulk_receipts=(True, True)),
        CASES['polygon'].sources, 'https://polygon-bor-rpc.publicnode.com', (98330707,),
    ),
    'arbitrum-sushi-v2-window': V2Window(
        replace(CASES['arbitrum-sushi-v2'], probe_height=500000661, quote_height=500000671,
                probe_hash='0x3bb9dfcde4e1ecd730633333851415baf7f04dddc10e26d0f24533828b5df62d',
                quote_hash='0x20e5ac87068ae20b9d3652eccceec19f141ce8ca87a9bd1f5e02b0ea5a9875c3',
                sources=('https://arbitrum.gateway.tenderly.co', 'https://arbitrum.drpc.org'),
                prefetch_bulk_receipts=(True, True)),
        CASES['arbitrum-sushi-v2'].sources, 'https://arb1.arbitrum.io/rpc',
        (500000664, 500000671), 'arbitrum-sushiswap-v2-swaps/1',
    ),
}


def run_v2_window(out, parser_binary, router_binary, window, *, sushi_v2_state_proof=False,
                  proof_rpc=None, proof_rpc_block_number=False):
    case = window.case
    first, end = case.probe_height, case.quote_height
    captured = prefetch_receipts(case)
    blocks = {}
    for height in range(first, end + 1):
        key = rpc_request_key('eth_getBlockByNumber', [hex(height), False])
        block, peer = (captured[source][key] for source in case.sources)
        require(peer['hash'] == block['hash'] and peer['parentHash'] == block['parentHash']
                and (height == first or block['parentHash'] == blocks[height - 1]['hash']), 'V2_WINDOW_ANCHOR')
        blocks[height] = block

    require(blocks[first]['hash'] == case.probe_hash and blocks[end]['hash'] == case.quote_hash, 'V2_WINDOW_ENDPOINTS')
    pool = case.static_pool
    topic = '0xd78ad95fa46c994b6551d0da85fc275fe613ce37657fb8d5e3d130840159d822'
    logs = rpc(window.witness, 'eth_getLogs', [dict(address=pool['id'], topics=[topic],
                                             fromBlock=hex(first + 1), toBlock=hex(end))])
    require(tuple(int(log['blockNumber'], 16) for log in logs) == window.swap_heights, 'V2_WINDOW_LOG_COUNT')
    expected = {}
    for log in logs:
        height, tx, index = [int(log[k], 16) for k in ('blockNumber', 'transactionIndex', 'logIndex')]
        block_hash = blocks[height]['hash']
        data = bytes.fromhex(log['data'][2:])
        require(log['blockHash'] == block_hash and log['address'] == pool['id'] and len(log['topics']) == 3
                and log['topics'][0] == topic and not log['removed'] and len(data) == 128, 'V2_WINDOW_LOG_IDENTITY')
        amounts = [str(int.from_bytes(data[i:i+32], 'big')) for i in range(0, len(data), 32)]
        expected.setdefault(height, []).append(dict(
            event_id=f'{case.chain}/{block_hash}/{tx}/{index}', tx_hash=log['transactionHash'],
            tx_index=tx, log_index=index, pool_id=pool['id'], token0=pool['token0'], token1=pool['token1'],
            **dict(zip(('amount0_in', 'amount1_in', 'amount0_out', 'amount1_out'), amounts, strict=True)),
        ))

    token = secrets.token_urlsafe(32)
    parser_port, router_port = free_port(), free_port()
    parser, router = f'http://127.0.0.1:{parser_port}', f'http://127.0.0.1:{router_port}'
    base = dict(key=case.chain, owner_service='chain-parser-go', assignment_version=1,
                genesis_hash=case.genesis, confirmation_tag='finalized', auto_reorg_window=16)
    head = first
    results = []
    with ExitStack() as stack:
        readers = [proxy(stack, source, lambda: head, captured[source]) for source in case.sources]
        parser_cfg = config_for('chain-parser-go', out / 'parser', token, parser_port)
        parser_cfg['history']['enabled'] = False
        parser_cfg['journal'].update(poll_interval_ms=500, request_timeout_ms=30000)
        parser_cfg['chains'] = [dict(
            base, rpc_urls=readers, pools=[pool], block_integrity='known-evm-native-commitments-v2',
            receipts_mode=case.receipts_mode,
            native_proof=dict(max_bytes=32 << 20, max_headers=32, max_window_blocks=8,
                              max_transactions=4096, max_lookahead=16),
            rpc_retry=dict(max_attempts=4, base_backoff_ms=250, max_backoff_ms=1200, attempt_timeout_ms=6500),
        )]
        if pool['protocol'] == 'sushiswap-v2':
            parser_cfg['chains'][0]['sushiswap_v2_journal'] = True
        if sushi_v2_state_proof:
            parser_cfg['chains'][0]['sushiswap_v2_state_proof'] = True
            configure_proof_rpc(stack, parser_cfg['chains'][0], proof_rpc, lambda: head, proof_rpc_block_number)
        owner = start(stack, 'chain-parser-go', parser_cfg, out / 'parser', parser_binary)
        wait(owner, parser + '/health/ready', token, lambda _: True, timeout=90)
        router_cfg = config_for('dex-router', out / 'router', token, router_port)
        router_cfg['chains'] = [dict(base, rpc_urls=[], pools=[])]
        router_cfg['journal'].update(source_urls=[parser], source_auth_tokens={parser: token})
        router_process = start(stack, 'dex-router', router_cfg, out / 'router', router_binary)
        prefix = f'{parser}/internal/chains/{case.chain}'
        previous = None
        for height, block in blocks.items():
            pinned = replace(case, quote_height=height, quote_hash=block['hash'])
            amounts = checked_reference(pinned, window.quote_sources, static_pool_reference)
            head = height
            options = wait(router_process, router + '/v1/quote-options', token, lambda state:
                           any(c.get('ready') and c['snapshotRef']['block']['hash'] == pinned.quote_hash
                               for c in state.get('chains', [])), timeout=90)
            chain, = options['chains']
            snapshot = chain['snapshotRef']
            quotes = check_static_pool_quotes(router, token, pinned, snapshot, amounts)
            for quote_result, chosen_key, objective, direction in (
                (quotes['forward'], 'grossBuyAmount', 'GROSS_OUTPUT_UPPER_BOUND', 1),
                (quotes['reverse'], 'grossBuyAmount', 'GROSS_OUTPUT_UPPER_BOUND', 1),
                *((response, 'requiredSellAmount', 'REQUIRED_INPUT_LOWER_BOUND', -1)
                  for response in quotes['exact_out']),
            ):
                bound = quote_result['quality'].get('objectiveBound', {})
                require(bound.get('scope') == 'RETAINED_SUPPORTED_UNISWAP_V2_AND_SUSHISWAP_V2_PATHS_AT_SNAPSHOT'
                        and bound.get('objective') == objective and bound.get('candidatePaths') == 1,
                        'V2_WINDOW_OBJECTIVE_BOUND_SCOPE')
                gap = direction * (int(bound['limitAtoms']) - int(quote_result[chosen_key]))
                require(gap >= 0 and bound['gapAtoms'] == str(gap), 'V2_WINDOW_OBJECTIVE_BOUND_GAP')
            item = dict(snapshot=snapshot, quotes=quotes)
            if previous:
                reply = read_http(f"{prefix}/journal?after={previous['journal_seq']}", token)
                require(reply['status'] == 200 and len(reply['body']) == 1, 'V2_WINDOW_JOURNAL')
                record, = reply['body']
                batch = record['normalized_facts']
                require(record['reference'] == snapshot and snapshot['journal_seq'] == previous['journal_seq'] + 1
                        and snapshot['online_generation'] == previous['online_generation']
                        and snapshot['block']['parent_hash'] == previous['block']['hash']
                        and fact_decoder_base(batch['decoder_version']) == window.decoder
                        and len(batch['blocks']) == 1 and batch['blocks'][0]['block'] == snapshot['block']
                        and batch['blocks'][0]['swaps'] == expected.get(height, []),
                        'V2_WINDOW_FACTS')
                item['facts'] = batch
            results.append(item)
            previous = snapshot
    report = dict(snapshots=results, quote_sources=window.quote_sources, swap_witness=window.witness)
    if sushi_v2_state_proof:
        report['sushiswap_v2_state_proof'] = True
        report['dedicated_proof_rpc'] = bool(proof_rpc)
        report['proof_rpc_block_number'] = proof_rpc_block_number
    write_window_report(out, report)


FACTORY_RPC_ARCHIVE_MAX = 512 << 20
FACTORY_PROBE_ARCHIVE_MAX = 8 << 20
PROBE_HEAD_STEP_SCHEDULE = 'head-step-v1'
SLIPSTREAM_PARSER_ARCHIVE = 'BASE_SLIPSTREAM_DYNAMIC_PARSER_ONLY_V1'
LFJ_PARSER_ARCHIVE = 'AVALANCHE_LFJ_V21_DYNAMIC_PARSER_ONLY_V1'
V3_FACTORY_PARSER_ARCHIVE = 'EVM_V3_FACTORY_PARSER_ONLY_V1'
V3_FACTORY_PARSER_DECODERS = {
    'ethereum-v3-follow': 'uniswap-v2-v3-swaps/1',
    'base-follow': 'op-stack-v2-v3-swaps/1',
    'optimism-velodrome-uniswap-follow': 'op-stack-v2-v3-swaps/1',
    'arbitrum-sushi-v2-follow': 'arbitrum-sushiswap-v2-swaps/1',
    'polygon-follow': 'uniswap-v2-v3-swaps/1',
    'bsc-v3-follow': 'bsc-pancake-swaps/1',
}
V3_FACTORY_PROOF_OPTIONS = {
    'base-follow': {'op_stack_v2_state_proof'},
    'optimism-velodrome-uniswap-follow': {'op_stack_v2_state_proof'},
    'arbitrum-sushi-v2-follow': {'sushi_v2_state_proof'},
    'bsc-v3-follow': {'pancake_v2_state_proof', 'pancake_v3_state_proof'},
}


def rpc_host_digest(url):
    host = urllib.parse.urlsplit(url).hostname
    require(bool(host), 'FACTORY_RPC_SOURCE_HOST')
    return hashlib.sha256(host.rstrip('.').lower().encode()).hexdigest()


FIXED_PROOF_ARCHIVE_NAME = 'fixed-proof-archive.json'


def fixed_proof_archive(path, pin, case):
    from base_fixed_proof_archive import load_base_fixed_proof_archive

    anchors = {case.probe_height: case.probe_hash, case.creation_height: case.creation_hash,
               case.quote_height: case.quote_hash}
    anchors.update(enumerate(case.quote_successors, case.quote_height + 1))
    return load_base_fixed_proof_archive(path, pin, chain=case.chain, genesis=case.genesis, anchors=anchors)


def factory_source_hosts(sources):
    return [rpc_host_digest(source) for source in sources]


def archived_factory_sources(case, hosts):
    prior = case.prior_sources or case.sources
    if hosts is None:
        return prior
    for sources in (case.sources, prior):
        if hosts == factory_source_hosts(sources):
            return sources
    raise ValueError('FACTORY_RPC_ARCHIVE_SOURCE_BINDING')


def factory_archive_digest(path):
    require(path.stat().st_size <= FACTORY_RPC_ARCHIVE_MAX, 'FACTORY_RPC_ARCHIVE_SIZE')
    checksum = hashlib.sha256()
    with path.open('rb') as stream:
        for chunk in iter(lambda: stream.read(1 << 20), b''):
            checksum.update(chunk)
    return checksum.hexdigest()


def factory_rpc_archive(directory, family, index, *, responses=None, expected=None):
    path = directory / f'{family}-rpc-{index}.json.gz'
    if responses is not None:
        with gzip.open(path, 'xb') as compressed:
            with io.TextIOWrapper(compressed, encoding='utf-8') as stream:
                json.dump(responses, stream, separators=(',', ':'))
                stream.flush()
                require(compressed.tell() <= FACTORY_RPC_ARCHIVE_MAX, 'FACTORY_RPC_ARCHIVE_SIZE')
        return factory_archive_digest(path)
    require(factory_archive_digest(path) == expected, 'FACTORY_RPC_ARCHIVE_DIGEST')
    with gzip.open(path, 'rb') as stream:
        raw = stream.read(FACTORY_RPC_ARCHIVE_MAX + 1)
    require(len(raw) <= FACTORY_RPC_ARCHIVE_MAX, 'FACTORY_RPC_ARCHIVE_SIZE')
    recorded = json.loads(raw, object_pairs_hook=unique_json_pairs)
    require(isinstance(recorded, dict), 'FACTORY_RPC_ARCHIVE_SHAPE')
    errors = recorded.get(RPC_ERROR_ARCHIVE_KEY, {})
    require(isinstance(errors, dict) and all(key not in recorded and valid_rpc_error(error)
                                             for key, error in errors.items()), 'FACTORY_RPC_ARCHIVE_ERRORS')
    return recorded


def probe_control_path(directory, phase):
    return directory / f'probe-controls-{phase}.json'


def read_probe_file(path, phase):
    with path.open('rb') as stream:
        raw = stream.read(FACTORY_PROBE_ARCHIVE_MAX + 1)
    require(0 < len(raw) <= FACTORY_PROBE_ARCHIVE_MAX, 'FACTORY_PROBE_ARCHIVE_SIZE')
    row = json.loads(raw, object_pairs_hook=unique_json_pairs)
    require(isinstance(row, dict) and type(row.get('version')) is int and row['version'] == 1
            and row.get('phase') == phase, 'FACTORY_PROBE_ARCHIVE_PHASE')
    return raw, row


def probe_archive_digests(manifest):
    require(type(manifest.get('restart_owner')) is bool, 'FACTORY_PROBE_ARCHIVE_MANIFEST')
    phases = {'startup', 'restart'} if manifest['restart_owner'] else {'startup'}
    digests = manifest.get('probe_controls_sha256')
    require(isinstance(digests, dict) and digests.keys() == phases
            and all(isinstance(value, str) and len(value) == 64 and all(c in '0123456789abcdef' for c in value)
                    for value in digests.values()), 'FACTORY_PROBE_ARCHIVE_MANIFEST')
    return digests


def verify_probe_archive(path, phase, expected=None):
    raw, row = read_probe_file(path, phase)
    digest = hashlib.sha256(raw).hexdigest()
    require(expected is None or digest == expected, 'FACTORY_PROBE_ARCHIVE_DIGEST')
    require(isinstance(row.get('draws'), list) and row['draws'], 'FACTORY_PROBE_ARCHIVE_EMPTY')
    return raw, digest, len(row['draws'])


def check_probe_audit(path, phase, process, recorded, replaying):
    require(process.returncode == 0, 'FACTORY_PROBE_OWNER_EXIT')
    _, audit = read_probe_file(path, phase)
    counts = ('recorded', 'consumed', 'remaining')
    require(audit.get('status') == 'ok' and all(type(audit.get(key)) is int and audit[key] >= 0 for key in counts)
            and audit['recorded'] == recorded
            and (0 < audit['consumed'] <= recorded and audit['consumed'] + audit['remaining'] == recorded
                 if replaying else audit['consumed'] == audit['remaining'] == 0), 'FACTORY_PROBE_OWNER_AUDIT')
    return {key: audit[key] for key in counts}


def refresh_provider_at_head(owner, prefix, token, chain, height, recorded):
    deadline = time.monotonic() + 40
    while True:
        result = read_http(prefix + '/acceptance-provider-refresh', token, {}, timeout=35)
        if result['status'] == 200:
            observation = result['body']
            break
        require(result['status'] == 429 and owner.poll() is None and time.monotonic() < deadline,
                'FACTORY_PROBE_REFRESH_FAILED')
        time.sleep(0.25)
    require(observation['Chain'] == chain, 'FACTORY_PROBE_REFRESH_CHAIN')
    supported = ('Identity', 'Head', 'CurrentHashPinned', 'CurrentCodePinned', 'CurrentCallPinned')
    qualified_heads = [row['HTTPHead'] for row in observation['Providers']
                       if all(row[key]['Status'] == 'supported' for key in supported)]
    block_key = rpc_request_key('eth_getBlockByNumber', [hex(height), False])
    hashes = {source[block_key]['hash'] for source in recorded.values() if block_key in source}
    require(len(hashes) == 1 and qualified_heads
            and all(head['Chain'] == chain and head['Height'] == height and head['Hash'] in hashes
                    for head in qualified_heads), 'FACTORY_PROBE_REFRESH_HEAD')


def factory_receipt_logs(recorded, block, topics_by_address, *, sealed_successors=False, sealed_prefix=False):
    number = block['number_or_slot']
    header = recorded[rpc_request_key('eth_getBlockByNumber', [hex(number), False])]
    require(header['number'] == hex(number) and header['hash'] == block['hash']
            and header['parentHash'] == block['parent_hash'] and int(header['timestamp'], 16) * 1000 == block['timestamp_ms'],
            'FACTORY_RECEIPT_BLOCK_IDENTITY')
    transactions = header['transactions']
    tx_keys = [rpc_request_key('eth_getTransactionReceipt', [transaction]) for transaction in transactions]
    if sealed_prefix:
        case = CASES['slipstream-swaps-follow']
        require(block.get('chain_key') == case.chain and number == case.creation_height
                and block['hash'] == case.creation_hash, 'SLIPSTREAM_PREFIX_RECEIPT_SCOPE')
        receipts = recorded[rpc_request_key('eth_getBlockReceipts', [block['hash']])]
    elif (block.get('chain_key') == 'evm:8453' and block['hash'] in CASES['slipstream-swaps-follow'].quote_successors
            and any(key not in recorded for key in tx_keys)):
        require(sealed_successors, 'SLIPSTREAM_SUCCESSOR_RECEIPT_SOURCE_UNBOUND')
        receipts = recorded[rpc_request_key('eth_getBlockReceipts', [block['hash']])]
    else:
        require(all(key in recorded for key in tx_keys), 'FACTORY_TRANSACTION_RECEIPTS_MISSING')
        receipts = [recorded[key] for key in tx_keys]
    logs = []
    for index, (transaction, receipt) in enumerate(zip(transactions, receipts, strict=True)):
        require(receipt['blockHash'] == block['hash'] and receipt['transactionHash'] == transaction
                and int(receipt['transactionIndex'], 16) == index, 'FACTORY_RECEIPT_TRANSACTION_IDENTITY')
        for log in receipt['logs']:
            if not log['topics'] or log['topics'][0] not in topics_by_address.get(log['address'], ()):
                continue
            require(not log.get('removed', False) and log['blockHash'] == block['hash'] and int(log['blockNumber'], 16) == number
                    and log['transactionHash'] == transaction and int(log['transactionIndex'], 16) == index,
                    'FACTORY_RECEIPT_LOG_IDENTITY')
            logs.append(log)
    return logs


def lfj_receipt_facts(recorded, case, block, pool):
    logs = factory_receipt_logs(recorded, block, {case.new_pool: (LFJ_SWAP_TOPIC,)})
    return decode_lfj_logs(logs, case.chain, case.new_pool, pool['token0'], pool['token1'])


def with_follow_factory(case, recorded, archive, digest):
    from avalanche_factory_archive import load_archive

    deployment = CASES['avalanche'].factory
    v3 = case.static_pool['v3']
    require(v3['expected_factory'] == deployment['address'], 'LFJ_FOLLOW_FACTORY_ADDRESS')
    expected = deployment['factory_code_sha256']
    load_archive(archive, digest, case, recorded, expected)
    # The owner must read and verify the dependency at every anchor itself.
    static = dict(case.static_pool, v3=dict(v3, expected_factory_code_sha256=expected))
    return replace(case, static_pool=static)


class LFJRouterFollower:
    """Observe each committed owner view before permitting another RPC head."""

    def __init__(self, child, url, token, chain):
        self.child, self.url, self.token, self.chain = child, url, token, chain
        self.views = []
        self.withdrawn = []
        self.last_snapshot = None

    def observe(self, snapshot):
        from avalanche_follow_quotes import check_snapshot

        ref = snapshot['reference']
        status = wait(self.child, f'{self.url}/internal/chains/{self.chain}/status', self.token,
                      lambda state: state['ready'] and state['snapshot_ref'] == ref, timeout=30)
        require(status['chain_key'] == self.chain and status['scope_pool_count'] == len(snapshot['pools'])
                and status['quote_view_id'] and all(v['view'] != status['quote_view_id'] for v in self.views),
                'LFJ_FOLLOW_ROUTER_SCOPE')
        result = check_snapshot(snapshot, self.url, self.token)
        require(result['reference'] == ref and result['view'] == status['quote_view_id']
                and self.child.poll() is None, 'LFJ_FOLLOW_ROUTER_VIEW')
        self.views.append(result)
        self.last_snapshot = snapshot

    def unavailable(self):
        from avalanche_follow_quotes import check_unavailable

        wait(self.child, self.url + '/v1/quote-options', self.token,
             lambda state: any(c['chainKey'] == self.chain and not c['ready'] for c in state['chains']),
             timeout=30)
        self.withdrawn = check_unavailable(self.last_snapshot, self.url, self.token)

    def evidence(self, report):
        expected = [report['created'], *report['blocks'], report['restart']['baseline'], *report['successors']]
        require([v['reference'] for v in self.views] == [s['reference'] for s in expected]
                and len(self.withdrawn) == 4 and self.child.poll() is None, 'LFJ_FOLLOW_ROUTER_COVERAGE')
        return dict(pid=self.child.pid, views=self.views, withdrawn=self.withdrawn)


def follow_lfj_owner(case, prefix, token, scope, recorded, owner, set_head, restart, *, follower=None):
    pool_protocols = {case.static_pool['id']: case.static_pool['protocol'], case.new_pool: 'lfj-lb-v21'}
    baseline_url = prefix + '/baseline'

    def read_baseline(block_hash):
        snapshot = wait(owner, baseline_url, token,
                        lambda state: state['reference']['block']['hash'] == block_hash)
        require({pool['pool_id']: pool['protocol'] for pool in snapshot['pools']} == pool_protocols,
                'LFJ_PARSER_POOL_SCOPE')
        if follower:
            v3 = next(p['v3'] for p in snapshot['pools'] if p['pool_id'] == case.static_pool['id'])
            require(v3['factory'] == case.static_pool['v3']['expected_factory']
                    and v3.get('factory_code_sha256') == case.static_pool['v3']['expected_factory_code_sha256'],
                    'LFJ_FOLLOW_FACTORY_IDENTITY')
        pool = next(pool for pool in snapshot['pools'] if pool['pool_id'] == case.new_pool)
        state, block = pool['lfj'], snapshot['reference']['block']
        require(state['factory'] == case.factory['address']
                and state['implementation'] == case.factory['pool_implementation']
                and {pool['token0'], pool['token1']} == {case.base_token, case.new_token}
                and state['block_number'] == block['number_or_slot'] and state['block_hash'] == block['hash']
                and state['timestamp'] * 1000 == block['timestamp_ms'], 'LFJ_PARSER_STATE_ANCHOR')
        return snapshot, pool

    def advance(previous, height, expected_hash):
        headers = [source[rpc_request_key('eth_getBlockByNumber', [hex(height), False])]
                   for source in recorded.values()]
        hashes = {header['hash'] for header in headers}
        require(len(hashes) == 1 and (expected_hash is None or expected_hash in hashes), 'LFJ_PARSER_TARGET_HASH')
        set_head(height)
        snapshot, pool = read_baseline(hashes.pop())
        current = snapshot['reference']
        require(current == dict(previous, block=current['block'], journal_seq=previous['journal_seq'] + 1)
                and current['block']['number_or_slot'] == height, 'LFJ_PARSER_SUCCESSOR_FENCE')
        response = read_http(f"{prefix}/journal?after={previous['journal_seq']}", token)
        require(response['status'] == 200 and len(response['body']) == 1, 'LFJ_PARSER_SUCCESSOR_JOURNAL')
        record, = response['body']
        batch = record['normalized_facts']
        members = batch['blocks']
        require(record['reference'] == current and record['pools'] == snapshot['pools']
                and record['kind'] == 'BLOCK_COMMIT' and not batch.get('reverted_blocks')
                and fact_decoder_base(batch['decoder_version']) == 'avalanche-lfj-v21-settled-swaps/2'
                and members and members[-1]['block'] == current['block'], 'LFJ_PARSER_SUCCESSOR_FACT_SCOPE')
        parent = previous['block']
        last_swap = None
        for member in members:
            block = member['block']
            require(block['chain_key'] == case.chain and block['number_or_slot'] == parent['number_or_slot'] + 1
                    and block['parent_hash'] == parent['hash'], 'LFJ_PARSER_EXECUTION_BLOCK_CONTINUITY')
            observed = [(block['number_or_slot'], swap) for swap in member['swaps'] if swap['pool_id'] == case.new_pool]
            for source in recorded.values():
                require(lfj_receipt_facts(source, case, block, pool) == observed, 'LFJ_PARSER_RECEIPT_FACTS')
            if observed:
                last_swap = observed[-1][1]
            parent = block
        if last_swap is not None:
            require(int(pool['lfj']['parameters']) >> 232 == last_swap['lfj_bin_id'], 'LFJ_PARSER_TERMINAL_ACTIVE_BIN')
        return snapshot, pool, record

    created, pool = read_baseline(case.creation_hash)
    require(created['reference'] == scope['snapshot_ref'] and pool['lfj']['bins'] == []
            and pool['lfj']['raw_reserve0'] == pool['lfj']['raw_reserve1'] == '0', 'LFJ_PARSER_EMPTY_CREATION')
    previous = created['reference']
    report = dict(created=created, blocks=[])
    if follower:
        follower.observe(created)
    for height in range(case.creation_height + 1, case.quote_height + 1):
        expected = case.quote_hash if height == case.quote_height else None
        snapshot, pool, record = advance(previous, height, expected)
        report['blocks'].append(record)
        if follower:
            follower.observe(snapshot)
        previous = snapshot['reference']
    require(pool['lfj']['bins'] and int(pool['lfj']['raw_reserve0']) > 0
            and int(pool['lfj']['raw_reserve1']) > 0, 'LFJ_PARSER_FUNDED_STATE')
    if restart is not None:
        owner, recovery = restart(previous)
        restored, _ = read_baseline(case.quote_hash)
        require(restored['reference'] == recovery['scope']['snapshot_ref']
                and restored['pools'] == snapshot['pools'], 'LFJ_PARSER_RESTORED_STATE')
        previous = restored['reference']
        report['restart'] = dict(recovery, baseline=restored)
        if follower:
            follower.observe(restored)
    report['successors'] = []
    for height, expected in enumerate(case.quote_successors, case.quote_height + 1):
        snapshot, _, record = advance(previous, height, expected)
        if follower:
            follower.observe(snapshot)
        previous = snapshot['reference']
        report['successors'].append(record)
    fact_blocks = [member for record in (*report['blocks'], *report['successors'])
                   for member in record['normalized_facts']['blocks']]
    report['execution_blocks'] = len(fact_blocks)
    report['discovered_pool_swap_facts'] = sum(swap['pool_id'] == case.new_pool
                                              for member in fact_blocks for swap in member['swaps'])
    if follower:
        report['router_follow'] = follower.evidence(report)
    return report


SLIPSTREAM_POOL_CREATED = '0xab0d57f0df537bb25e80245ef7748fa62353808c54d6e528a9dd20887aed9ac2'
SLIPSTREAM_INITIALIZE = '0x98636036cb66a9c19a37435efc1e90142190214e8abeb821bdba3f2990dd4c95'
SLIPSTREAM_SWAP = '0xc42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67'
SLIPSTREAM_DISCOVERY_TICK_SPACING = 200


def slipstream_receipt_position(log):
    return dict(tx_hash=log['transactionHash'], tx_index=int(log['transactionIndex'], 16),
                log_index=int(log['logIndex'], 16))


def slipstream_receipt_price(data):
    price, tick = int.from_bytes(data[:32], 'big'), int.from_bytes(data[-32:], 'big', signed=True)
    require(0 < price < 1 << 160 and -887272 <= tick <= 887272, 'SLIPSTREAM_RECEIPT_PRICE')
    return dict(sqrt_price_x96=str(price), tick=tick)


def slipstream_event_identity(case, block, swap):
    return dict(swap, pool_id=case.new_pool, token0=case.new_token, token1=case.base_token,
                event_id=f"{case.chain}/{block['hash']}/{swap['tx_index']}/{swap['log_index']}")


def slipstream_receipt_swaps(logs, case, block):
    swaps = []
    for log in logs:
        if log['topics'][0] != SLIPSTREAM_SWAP:
            continue
        data = bytes.fromhex(log['data'][2:])
        require(len(log['topics']) == 3 and len(data) == 160, 'SLIPSTREAM_SWAP_RECEIPT_LAYOUT')
        amount0 = int.from_bytes(data[:32], 'big', signed=True)
        amount1 = int.from_bytes(data[32:64], 'big', signed=True)
        liquidity = int.from_bytes(data[96:128], 'big')
        require(liquidity < 1 << 128 and not (amount0 > 0 and amount1 > 0 or amount0 < 0 and amount1 < 0),
                'SLIPSTREAM_SWAP_RECEIPT_VALUES')
        amounts = dict(amount0_in=str(max(0, amount0)), amount1_in=str(max(0, amount1)),
                       amount0_out=str(max(0, -amount0)), amount1_out=str(max(0, -amount1)))
        concentrated = dict(slipstream_receipt_price(data[64:]), liquidity=str(liquidity))
        fact = dict(slipstream_receipt_position(log), **amounts, concentrated=concentrated)
        swaps.append(slipstream_event_identity(case, block, fact))
    return swaps


def slipstream_creation_facts(case, block, recorded, *, tick_spacing=SLIPSTREAM_DISCOVERY_TICK_SPACING,
                              sealed_prefix=False):
    word = lambda address: '0x' + address[2:].zfill(64)
    logs = factory_receipt_logs(recorded, block, {case.factory['address']: (SLIPSTREAM_POOL_CREATED,),
                                                 case.new_pool: (SLIPSTREAM_INITIALIZE, SLIPSTREAM_SWAP)},
                                sealed_prefix=sealed_prefix)
    creations = [log for log in logs if log['topics'][0] == SLIPSTREAM_POOL_CREATED
                 and log['data'] == word(case.new_pool)]
    initializations = [log for log in logs if log['topics'][0] == SLIPSTREAM_INITIALIZE]
    require(len(creations) == len(initializations) == 1, 'SLIPSTREAM_CREATION_RECEIPT_EVENTS')
    creation, initialization = creations[0], initializations[0]
    spacing = f'0x{tick_spacing:064x}'
    require(creation['topics'] == [SLIPSTREAM_POOL_CREATED, word(case.new_token), word(case.base_token), spacing]
            and initialization['topics'] == [SLIPSTREAM_INITIALIZE]
            and creation['transactionHash'] == initialization['transactionHash']
            and int(initialization['logIndex'], 16) < int(creation['logIndex'], 16),
            'SLIPSTREAM_CREATION_RECEIPT_IDENTITY')
    data = bytes.fromhex(initialization['data'][2:])
    require(len(data) == 64, 'SLIPSTREAM_INITIALIZE_RECEIPT_LAYOUT')
    return dict(creation=slipstream_receipt_position(creation),
                initialization=dict(slipstream_receipt_position(initialization), **slipstream_receipt_price(data)),
                swaps=slipstream_receipt_swaps(logs, case, block))


def follow_slipstream_owner(case, prefix, token, scope, recorded, owner, set_head, restart, *,
                            sealed_successors=False, sealed_prefix=False):
    protocols = {case.static_pool['id']: case.static_pool['protocol'], case.new_pool: 'aerodrome-slipstream-context'}

    def read_baseline(block_hash):
        snapshot = wait(owner, prefix + '/baseline', token,
                        lambda state: state['reference']['block']['hash'] == block_hash, timeout=240)
        require({pool['pool_id']: pool['protocol'] for pool in snapshot['pools']} == protocols,
                'SLIPSTREAM_PARSER_POOL_SCOPE')
        pool = next(pool for pool in snapshot['pools'] if pool['pool_id'] == case.new_pool)
        state, block = pool['slipstream_context'], snapshot['reference']['block']
        core = state['core']
        require(pool['token0'] == case.new_token and pool['token1'] == case.base_token
                and core['factory'] == case.factory['address'] and core['factory_code_sha256'] == case.factory['factory_code_sha256']
                and core['implementation'] == case.factory['pool_implementation']
                and core['implementation_code_sha256'] == case.factory['pool_implementation_code_sha256']
                and core['code_sha256'] == case.factory['pool_code_sha256']
                and core['tick_spacing'] == SLIPSTREAM_DISCOVERY_TICK_SPACING
                and state['factory_registered'] is True and state['unlocked'] is True and state['observation_cardinality'] > 0
                and state['block_number'] == block['number_or_slot'] and state['block_hash'] == block['hash']
                and state['timestamp'] * 1000 == block['timestamp_ms'], 'SLIPSTREAM_PARSER_STATE_ANCHOR')
        return snapshot, core

    created, core = read_baseline(case.creation_hash)
    previous = created['reference']
    block = previous['block']
    require(previous == scope['snapshot_ref'] and block['number_or_slot'] == case.creation_height
            and block['parent_hash'] == case.probe_hash, 'SLIPSTREAM_PARSER_CREATION_SCOPE')
    creation = [slipstream_creation_facts(case, block, source, sealed_prefix=sealed_prefix)
                for source in recorded.values()]
    require(all(facts == creation[0] for facts in creation), 'SLIPSTREAM_CREATION_RECEIPT_DISAGREEMENT')
    # Mint and Burn can change liquidity, while price and tick follow the most recent Swap or Initialize.
    last_price = creation[0]['swaps'][-1]['concentrated'] if creation[0]['swaps'] else creation[0]['initialization']
    require(all(core[field] == last_price[field] for field in ('sqrt_price_x96', 'tick')),
            'SLIPSTREAM_PARSER_INITIALIZED_PRICE')
    report = dict(created=created, creation_receipts=creation[0], successors=[])
    if restart is not None:
        owner, recovery = restart(previous)
        restored, _ = read_baseline(case.creation_hash)
        require(restored['reference'] == recovery['scope']['snapshot_ref']
                and restored['reference']['canonical_epoch'] == previous['canonical_epoch']
                and restored['pools'] == created['pools'],
                'SLIPSTREAM_PARSER_RESTORED_STATE')
        previous = restored['reference']
        report['restart'] = dict(recovery, baseline=restored)

    swap_count = 0
    for height, block_hash in enumerate(case.quote_successors, case.creation_height + 1):
        set_head(height)
        snapshot, core = read_baseline(block_hash)
        current = snapshot['reference']
        block = current['block']
        require(current == dict(previous, block=block, journal_seq=previous['journal_seq'] + 1)
                and block['number_or_slot'] == height and block['parent_hash'] == previous['block']['hash'],
                'SLIPSTREAM_PARSER_SUCCESSOR_FENCE')
        response = read_http(f"{prefix}/journal?after={previous['journal_seq']}", token)
        require(response['status'] == 200 and len(response['body']) == 1, 'SLIPSTREAM_SUCCESSOR_JOURNAL')
        record, = response['body']
        batch = record['normalized_facts']
        require(record['reference'] == current and record['pools'] == snapshot['pools']
                and record['kind'] == 'BLOCK_COMMIT' and not batch.get('reverted_blocks')
                and fact_decoder_base(batch['decoder_version']) == 'base-slipstream-swaps/1'
                and len(batch['blocks']) == 1 and batch['blocks'][0]['block'] == block,
                'SLIPSTREAM_SUCCESSOR_FACT_SCOPE')
        observed = [swap for swap in batch['blocks'][0]['swaps'] if swap['pool_id'] == case.new_pool]
        for source in recorded.values():
            logs = factory_receipt_logs(source, block, {case.new_pool: (SLIPSTREAM_SWAP,)},
                                        sealed_successors=sealed_successors)
            require(slipstream_receipt_swaps(logs, case, block) == observed, 'SLIPSTREAM_SUCCESSOR_RECEIPT_FACTS')
        expected = [slipstream_event_identity(case, block, swap)
                    for at, swap in case.expected_slipstream_swaps if at == height]
        require([{field: value for field, value in swap.items() if field != 'concentrated'} for swap in observed] == expected,
                'SLIPSTREAM_SUCCESSOR_SWAP_FACTS')
        if observed:
            last_price = observed[-1]['concentrated']
            require(all(core[field] == last_price[field] for field in ('sqrt_price_x96', 'tick')),
                    'SLIPSTREAM_SUCCESSOR_SWAP_PRICE')
        swap_count += len(observed)
        report['successors'].append(record)
        previous = current
    require(swap_count == len(case.expected_slipstream_swaps) > 0, 'SLIPSTREAM_PARSER_SWAP_WINDOW')
    report.update(execution_blocks=len(report['successors']), discovered_pool_swap_facts=swap_count)
    return report


V3_POOL_CREATED = '0x783cca1c0412dd0d695e784568c96da2e9c22ff989357a2e8b1d9b2b4e6b7118'
V2_SWAP = '0xd78ad95fa46c994b6551d0da85fc275fe613ce37657fb8d5e3d130840159d822'
OP_STACK_V2_SWAP = '0xb3e2773606abfd36b5bd91394b3a54d1398336c65005baf7bf7a05efeffaf75b'
PANCAKE_V3_SWAP = '0x19b47279256b2a23a1665c810c8d55a1758940ee09377d4f8d26497a3577dc83'
V3_MINT = '0x7a53080ba414158be7ec69b987b5fb7d07dee101fe85488f0853ae16239d0bde'
V3_BURN = '0x0c396cd989a39f4459b5fa1aed6a9a8dcdbc45908acfd67e028cd568da98982c'
FACTORY_SWAP_TOPICS = {
    'uniswap-v2': V2_SWAP, 'uniswap-v2-complete': V2_SWAP, 'sushiswap-v2': V2_SWAP, 'pancake-v2': V2_SWAP,
    'aerodrome-v2-volatile': OP_STACK_V2_SWAP, 'velodrome-v2-volatile': OP_STACK_V2_SWAP,
    'uniswap-v3': SLIPSTREAM_SWAP, 'pancake-v3': PANCAKE_V3_SWAP,
}


def v3_creation_receipt(source, case, block, pool):
    address = case.factory['address']
    logs = factory_receipt_logs(source, block, {address: (V3_POOL_CREATED,)})
    encoded_pool = bytes.fromhex(case.new_pool[2:]).rjust(32, b'\x00')
    matches = [(log, bytes.fromhex(log['data'][2:])) for log in logs
               if log['data'][66:] == encoded_pool.hex()]
    require(len(matches) == 1, 'V3_FACTORY_CREATION_RECEIPT')
    (log, data), = matches
    topics = log['topics']
    require(len(data) == 64 and len(topics) == 4
            and topics[1:3] == ['0x' + pool[name][2:].rjust(64, '0') for name in ('token0', 'token1')]
            and len(bytes.fromhex(topics[3][2:])) == 32, 'V3_FACTORY_CREATION_LAYOUT')
    fee = int(topics[3], 16)
    spacing = int.from_bytes(data[:32], 'big', signed=True)
    require(0 < spacing < 1 << 23 and fee < 10**6 and spacing == pool['v3']['tick_spacing']
            and pool['fee_numerator'] * 10**6 == fee * pool['fee_denominator'], 'V3_FACTORY_CREATION_POOL_STATE')
    return dict(slipstream_receipt_position(log), factory=address, pool_id=pool['pool_id'],
                token0=pool['token0'], token1=pool['token1'], fee=fee, tick_spacing=spacing)


def v3_position_receipt(log, data, identity):
    topic, owner, lower, upper = log['topics']
    mint = topic == V3_MINT
    offset = 32 if mint else 0
    require(len(data) == offset + 96 and len(owner) == 66 and owner[2:26] == '0' * 24
            and len(lower) == len(upper) == 66, 'V3_FACTORY_POSITION_LAYOUT')
    tick_lower, tick_upper = (int.from_bytes(bytes.fromhex(word[2:]), 'big', signed=True) for word in (lower, upper))
    liquidity, amount0, amount1 = (int.from_bytes(data[i:i + 32], 'big') for i in range(offset, offset + 96, 32))
    require(-887272 <= tick_lower < tick_upper <= 887272 and liquidity < 1 << 128, 'V3_FACTORY_POSITION_BOUNDS')
    position = dict(identity, kind='MINT' if mint else 'BURN', amount_unit='token-atom',
                    amount0=str(amount0), amount1=str(amount1),
                    concentrated=dict(owner='0x' + owner[26:].lower(), tick_lower=tick_lower,
                                      tick_upper=tick_upper, liquidity=str(liquidity)))
    if mint:
        require(not any(data[:12]), 'V3_FACTORY_POSITION_SENDER')
        position['sender'] = '0x' + data[12:32].hex()
    return position


def v3_window_receipt_facts(source, case, block, pools):
    topics = {pool_id: (FACTORY_SWAP_TOPICS[pool['protocol']],) for pool_id, pool in pools.items()}
    topics[case.new_pool] += (SLIPSTREAM_INITIALIZE, V3_MINT, V3_BURN)
    logs = factory_receipt_logs(source, block, topics)
    swaps, liquidity_facts = [], []
    for log in logs:
        topic = log['topics'][0]
        pool = pools[log['address']]
        data = bytes.fromhex(log['data'][2:])
        position = slipstream_receipt_position(log)
        identity = dict(position, pool_id=pool['pool_id'], token0=pool['token0'], token1=pool['token1'],
                        event_id=f"{case.chain}/{block['hash']}/{position['tx_index']}/{position['log_index']}")
        if topic == SLIPSTREAM_INITIALIZE:
            require(len(log['topics']) == 1 and len(data) == 64, 'V3_FACTORY_INITIALIZATION_LAYOUT')
            price = dict(slipstream_receipt_price(data), liquidity='0')
            liquidity_facts.append(dict(identity, kind='INITIALIZE', initialization=price, amount_unit='token-atom',
                                        amount0='0', amount1='0'))
            continue
        if topic in (V3_MINT, V3_BURN):
            require(len(log['topics']) == 4, 'V3_FACTORY_POSITION_TOPICS')
            liquidity_facts.append(v3_position_receipt(log, data, identity))
            continue
        require(len(log['topics']) == 3 and all(len(subject) == 66 and subject[2:26] == '0' * 24
                                               for subject in log['topics'][1:]), 'V3_FACTORY_SWAP_TOPICS')
        if topic in (V2_SWAP, OP_STACK_V2_SWAP):
            require(len(data) == 128, 'V3_FACTORY_PAIR_SWAP_LAYOUT')
            amounts = [int.from_bytes(data[i:i + 32], 'big') for i in range(0, 128, 32)]
        else:
            require(len(data) == (224 if topic == PANCAKE_V3_SWAP else 160), 'V3_FACTORY_CL_SWAP_LAYOUT')
            deltas = [int.from_bytes(data[i:i + 32], 'big', signed=True) for i in (0, 32)]
            amounts = [max(delta, 0) for delta in (*deltas, *(-delta for delta in deltas))]
            require(not (amounts[0] and amounts[1]) and not (amounts[2] and amounts[3]), 'V3_FACTORY_CL_SWAP_SIGNS')
            if topic == PANCAKE_V3_SWAP:
                fees = [int.from_bytes(data[i:i + 32], 'big') for i in (160, 192)]
                require(all(fee < 1 << 128 and fee <= amount for fee, amount in zip(fees, amounts[:2], strict=True)),
                        'V3_FACTORY_PANCAKE_PROTOCOL_FEES')
        swap = dict(identity, amount0_in=str(amounts[0]), amount1_in=str(amounts[1]),
                    amount0_out=str(amounts[2]), amount1_out=str(amounts[3]))
        if topic in (SLIPSTREAM_SWAP, PANCAKE_V3_SWAP):
            liquidity = int.from_bytes(data[96:128], 'big')
            require(liquidity < 1 << 128, 'V3_FACTORY_CL_SWAP_LIQUIDITY')
            swap['concentrated'] = dict(slipstream_receipt_price(data[64:160]), liquidity=str(liquidity))
        swaps.append(swap)
    require(sum(fact['kind'] == 'INITIALIZE' for fact in liquidity_facts) <= 1
            and len({fact['log_index'] for fact in (*swaps, *liquidity_facts)}) == len(swaps) + len(liquidity_facts),
            'V3_FACTORY_RECEIPT_EVENT_IDENTITIES')
    return dict(swaps=swaps, liquidity_facts=liquidity_facts)


def follow_v3_factory_owner(case, decoder, prefix, token, scope, recorded, owner, set_head, restart):
    static = case.static_pool

    def read_baseline(block_hash):
        snapshot = wait(owner, prefix + '/baseline', token,
                        lambda state: state['reference']['block']['hash'] == block_hash)
        pools = {pool['pool_id']: pool for pool in snapshot['pools']}
        require(len(snapshot['pools']) == len(pools) == 2 and set(pools) == {static['id'], case.new_pool}
                and all(pool['chain_key'] == case.chain for pool in pools.values()), 'V3_FACTORY_PARSER_POOL_SCOPE')
        existing, new = pools[static['id']], pools[case.new_pool]
        protocols = {static['protocol']}
        if static['protocol'] == 'uniswap-v2':
            protocols.add('uniswap-v2-complete')
        require(existing['protocol'] in protocols and (existing['token0'], existing['token1']) == (static['token0'], static['token1'])
                and new['protocol'] == case.factory['version']
                and [new['token0'], new['token1']] == sorted((case.new_token, case.base_token))
                and new['v3']['factory'] == case.factory['address']
                and new['v3'].get('factory_code_sha256', case.factory['factory_code_sha256']) == case.factory['factory_code_sha256'],
                'V3_FACTORY_PARSER_POOL_IDENTITY')
        return snapshot, pools

    def shared_facts(block, pools):
        facts = [v3_window_receipt_facts(source, case, block, pools) for source in recorded.values()]
        require(all(value == facts[0] for value in facts), 'V3_FACTORY_RECEIPT_DISAGREEMENT')
        return facts[0]

    def check_price(facts, pool_state):
        positions_with_price = [dict(fact['initialization'], log_index=fact['log_index'])
                                for fact in facts['liquidity_facts'] if fact['kind'] == 'INITIALIZE']
        positions_with_price.extend(dict(swap['concentrated'], log_index=swap['log_index'])
                                    for swap in facts['swaps'] if swap['pool_id'] == case.new_pool)
        if positions_with_price:
            latest = max(positions_with_price, key=lambda event: event['log_index'])
            require(all(pool_state[key] == latest[key] for key in ('sqrt_price_x96', 'tick')),
                    'V3_FACTORY_PARSER_PRICE')

    created, pools = read_baseline(case.creation_hash)
    previous = created['reference']
    block = previous['block']
    require(previous == scope['snapshot_ref'] and block['number_or_slot'] == case.creation_height
            and block['parent_hash'] == case.probe_hash, 'V3_FACTORY_PARSER_CREATION_SCOPE')
    creations = [v3_creation_receipt(source, case, block, pools[case.new_pool]) for source in recorded.values()]
    require(all(creation == creations[0] for creation in creations), 'V3_FACTORY_CREATION_RECEIPT_DISAGREEMENT')
    creation_facts = shared_facts(block, pools)
    initializations = [fact for fact in creation_facts['liquidity_facts'] if fact['kind'] == 'INITIALIZE']
    require(len(initializations) == 1 and creations[0]['log_index'] < initializations[0]['log_index'],
            'V3_FACTORY_CREATION_INITIALIZATION_ORDER')
    check_price(creation_facts, pools[case.new_pool]['v3'])
    report = dict(created=created, creation_receipts=dict(pool_created=creations[0], **creation_facts),
                  successors=[], receipt_windows=[])

    def advance(height, pinned_hash=None):
        nonlocal previous
        headers = [source[rpc_request_key('eth_getBlockByNumber', [hex(height), False])] for source in recorded.values()]
        hashes = {header['hash'] for header in headers if header['number'] == hex(height)}
        require(len(hashes) == 1 and all(header['hash'] in hashes and header['number'] == hex(height)
                                         for header in headers), 'V3_FACTORY_BLOCK_DISAGREEMENT')
        block_hash, = hashes
        require(pinned_hash is None or block_hash == pinned_hash, 'V3_FACTORY_PINNED_BLOCK_CHANGED')
        set_head(height)
        snapshot, scoped = read_baseline(block_hash)
        current = snapshot['reference']
        block = current['block']
        require(block['number_or_slot'] == height and block['parent_hash'] == previous['block']['hash']
                and current == dict(previous, block=block, journal_seq=previous['journal_seq'] + 1),
                'V3_FACTORY_PARSER_SUCCESSOR_FENCE')
        response = read_http(f"{prefix}/journal?after={previous['journal_seq']}", token)
        require(response['status'] == 200 and len(response['body']) == 1, 'V3_FACTORY_PARSER_JOURNAL')
        record, = response['body']
        batch = record['normalized_facts']
        decoder_version = batch['decoder_version']
        require(record['reference'] == current and record['pools'] == snapshot['pools']
                and record['kind'] == 'BLOCK_COMMIT' and not batch.get('reverted_blocks')
                and decoder_version.partition('+')[0] == decoder and decoder_version.endswith('+cl-journal/1')
                and len(batch['blocks']) == 1 and batch['blocks'][0]['block'] == block, 'V3_FACTORY_PARSER_FACT_SCOPE')
        facts = shared_facts(block, scoped)
        check_price(facts, scoped[case.new_pool]['v3'])
        parsed = batch['blocks'][0]
        require((parsed['swaps'] or []) == facts['swaps'], 'V3_FACTORY_PARSER_RECEIPT_SWAPS')
        liquidity = [fact for fact in (parsed.get('liquidity') or []) if fact['pool_id'] == case.new_pool]
        require(liquidity == facts['liquidity_facts'], 'V3_FACTORY_PARSER_RECEIPT_LIQUIDITY')
        report['receipt_windows'].append(dict(
            block=block, swap_facts=len(facts['swaps']), liquidity_facts=liquidity,
            discovered_pool_swap_facts=sum(swap['pool_id'] == case.new_pool for swap in facts['swaps']),
        ))
        previous = current
        return snapshot, record

    target = created
    for height in range(case.creation_height + 1, case.quote_height + 1):
        target, _ = advance(height, case.quote_hash if height == case.quote_height else None)
    require(previous['block']['hash'] == case.quote_hash, 'V3_FACTORY_TARGET_BLOCK')
    target_pool = next(pool for pool in target['pools'] if pool['pool_id'] == case.new_pool)
    require(int(target_pool['v3']['sqrt_price_x96']) > 0 and int(target_pool['v3']['liquidity']) > 0,
            'V3_FACTORY_TARGET_LIQUIDITY')
    if int(pools[case.new_pool]['v3']['liquidity']) == 0:
        require(any(fact['kind'] == 'MINT' and int(fact['concentrated']['liquidity']) > 0
                    for row in report['receipt_windows'] for fact in row['liquidity_facts']),
                'V3_FACTORY_FUNDING_RECEIPT')
    report['target'] = target
    if restart is not None:
        owner, recovery = restart(previous)
        restored, _ = read_baseline(case.quote_hash)
        require(restored['reference'] == recovery['scope']['snapshot_ref']
                and restored['reference']['block'] == previous['block']
                and restored['reference']['canonical_epoch'] == previous['canonical_epoch']
                and restored['pools'] == target['pools'], 'V3_FACTORY_PARSER_RESTORED_STATE')
        previous = restored['reference']
        report['restart'] = dict(recovery, baseline=restored)

    for height, block_hash in enumerate(case.quote_successors, case.quote_height + 1):
        _, record = advance(height, block_hash)
        report['successors'].append(record)
    report.update(execution_blocks=len(report['receipt_windows']),
                  discovered_pool_swap_facts=sum(row['discovered_pool_swap_facts'] for row in report['receipt_windows']))
    return report


def run(out, parser_binary, router_binary, case=CASES['ethereum'], *, restart_owner=False, quote_sources=None,
        uniswap_v2_state_proof=False, pancake_v2_state_proof=False, pancake_v3_state_proof=False,
        pancake_v3_swap_state=False,
        op_stack_v2_state_proof=False, lfj_v21_state_proof=False, slipstream_state_proof=False,
        sushi_v2_state_proof=False, proof_rpc=None, proof_rpc_block_number=False, proof_rpc_storage_batch_size=0,
        parser_only=False, replay_directory=None, case_name=None, parser_acceptance_binary=None,
        expected_capture_sha256=None, proof_archive_path=None, proof_archive_sha256=None, follow_router_binary=None,
        follow_factory_archive=None, follow_factory_sha256=None):
    require((follow_router_binary is None) == (follow_factory_archive is None) == (follow_factory_sha256 is None),
            'LFJ_FOLLOW_FACTORY_PIN')
    if follow_router_binary:
        require(case_name == 'avalanche-lfj-follow' and replay_directory is not None and expected_capture_sha256
                and lfj_v21_state_proof and router_binary is None, 'LFJ_FOLLOW_REPLAY_OPTIONS')
        router_digest = hashlib.sha256(follow_router_binary.read_bytes()).hexdigest()
    require(replay_directory is None or parser_only and parser_acceptance_binary, 'FACTORY_PROBE_REPLAY_BINARY')
    require(expected_capture_sha256 is None or replay_directory is not None, 'FACTORY_RPC_ARCHIVE_MANIFEST_PIN')
    require((proof_archive_path is None) == (proof_archive_sha256 is None), 'FACTORY_FIXED_PROOF_ARCHIVE_PIN')
    token = secrets.token_urlsafe(32)
    slipstream = case.factory['version'] == 'aerodrome-slipstream'
    sushi = case.chain == 'evm:42161' and case.static_pool['protocol'] == 'sushiswap-v2'
    polygon_v3 = case.chain == 'evm:137' and case.factory['version'] == 'uniswap-v3'
    pancake = case.factory['version'] == 'pancake-v3'
    factory_decoder = V3_FACTORY_PARSER_DECODERS.get(case_name) if parser_only else None
    if proof_rpc_storage_batch_size is None:
        proof_rpc_storage_batch_size = 0
    static_token = None
    if case.cross_dex_sell_amount is not None:
        pair = {case.static_pool['token0'], case.static_pool['token1']}
        require(len(pair) == 2 and case.base_token in pair and case.new_token not in pair, 'CROSS_DEX_TOKEN_PATH')
        static_token = (pair - {case.base_token}).pop()
    forward_amount, reverse_amount = case.forward_amount, case.reverse_amount
    reference_sources = quote_sources or case.sources
    exact_out = None
    direct_static_reference = None
    direct_static_successors = {}
    static = case.static_pool
    stable = uses_stable_curve(static)
    static_quote_field = 'v2_pair_quotes' if 'v2' in static else (
        'stable_pool_quotes' if stable else 'volatile_pool_quotes')
    if not parser_only and not case.expect_empty and (stable or uniswap_v2_state_proof or pancake_v2_state_proof or sushi_v2_state_proof or (
            op_stack_v2_state_proof and static['protocol'] in ('velodrome-v2-volatile', 'aerodrome-v2-volatile')) or (
            case.quote_successors and ('v2' in static or static['protocol'] in
            ('velodrome-v2-volatile', 'aerodrome-v2-volatile')))):
        direct_static_reference = checked_reference(case, reference_sources, static_pool_reference)
    mixed_exact_out = None
    successors = []
    successor_direct = {}
    if parser_only:
        mixed = None
    elif case.factory['version'] in ('velodrome-v2', 'aerodrome-v2'):
        require(len(set(factory_source_hosts(reference_sources))) >= 2, 'DISCOVERED_VOLATILE_REFERENCE_SOURCES')
        exact_out = checked_reference(case, reference_sources, discovered_volatile_reference)
        mixed = None
    elif case.lfj_quote_inputs:
        def mixed_lfj_reference(block_case, endpoint):
            return lfj_reference(endpoint, block_case, True, include_direct=True)

        lfj_witness = checked_reference(case, reference_sources, mixed_lfj_reference)
        for number, block_hash in enumerate(case.quote_successors, case.quote_height + 1):
            successor = replace(case, quote_height=number, quote_hash=block_hash)
            successors.append((successor, checked_reference(successor, reference_sources, mixed_lfj_reference)))
    elif slipstream:
        forward_amount, reverse_amount, exact_out, mixed, mixed_exact_out = checked_reference(
            case, reference_sources, slipstream_reference,
        )
        for height, block_hash in enumerate(case.quote_successors, case.quote_height + 1):
            successor = replace(case, quote_height=height, quote_hash=block_hash)
            successor_forward, successor_reverse, successor_exact_out, exact_in_amounts, exact_out_amounts = checked_reference(
                successor, reference_sources, slipstream_reference,
            )
            successors.append((successor, successor_forward, exact_in_amounts, exact_out_amounts))
            successor_direct[height] = (successor_forward, successor_reverse, successor_exact_out)
    elif pancake or (case.cross_dex_sell_amount is not None and case.factory['version'] == 'uniswap-v3'):
        reference = pancake_cross_dex_amounts if pancake else clone_v3_cross_dex_amounts
        reverse_input = forward_amount

        def mixed_reference(block_case, endpoint):
            return reference(block_case, endpoint, static_token, reverse_input)

        mixed, mixed_exact_out, (direct_forward, direct_reverse, exact_out) = checked_reference(
            case, reference_sources, mixed_reference,
        )
        require((direct_forward, direct_reverse) == (forward_amount, reverse_amount),
                'FACTORY_PINNED_V3_QUOTE_CHANGED')
        for height, block_hash in enumerate(case.quote_successors, case.quote_height + 1):
            successor = replace(case, quote_height=height, quote_hash=block_hash)
            exact_in_amounts, exact_out_amounts, direct = checked_reference(
                successor, reference_sources, mixed_reference,
            )
            successors.append((successor, reverse_input, exact_in_amounts, exact_out_amounts))
            successor_direct[height] = direct
    else:
        mixed = None
    if direct_static_reference is not None:
        for successor, *_ in successors:
            direct_static_successors[successor.quote_height] = checked_reference(
                successor, reference_sources, static_pool_reference,
            )
    baseline_tip, admission_tip = case.settlement_heads or (case.creation_height - 1, case.creation_height)
    height = baseline_tip
    parser_port, router_port = free_port(), free_port()
    parser, router = f'http://127.0.0.1:{parser_port}', f'http://127.0.0.1:{router_port}'
    prefix = f'{parser}/internal/chains/{case.chain}'
    source_status = prefix + '/source-status'
    base = dict(key=case.chain, owner_service='chain-parser-go', assignment_version=1,
                genesis_hash=case.genesis, confirmation_tag='finalized', auto_reorg_window=8)
    pool_ids = {case.static_pool['id'], case.new_pool}
    proof_records = {}
    proof_host_digest = rpc_host_digest(proof_rpc) if parser_only and proof_rpc and replay_directory is None else None
    proof_operator_pin = (rpc_operator_digest(urllib.parse.urlsplit(proof_rpc).hostname.rstrip('.').lower())
                          if proof_host_digest else None)
    probe_refresh_schedule = PROBE_HEAD_STEP_SCHEDULE if parser_acceptance_binary else None
    probe_digests = {}
    sealed_successors_case = parser_only and slipstream_state_proof and case_name == 'slipstream-swaps-follow'
    proof_archive = None
    if proof_archive_path is not None:
        require(sealed_successors_case and replay_directory is None and proof_rpc and parser_acceptance_binary,
                'FACTORY_FIXED_PROOF_ARCHIVE_OPTIONS')
        proof_archive = fixed_proof_archive(proof_archive_path, proof_archive_sha256, case)
    sealed_successors_digest = None
    sealed_prefix_digest = None
    archive_family, archive_scope = ('slipstream', SLIPSTREAM_PARSER_ARCHIVE) if slipstream else ('lfj', LFJ_PARSER_ARCHIVE)
    if factory_decoder:
        archive_family, archive_scope = 'factory', V3_FACTORY_PARSER_ARCHIVE
        factory_flags = dict(pancake_v2_state_proof=pancake_v2_state_proof, pancake_v3_state_proof=pancake_v3_state_proof,
                             op_stack_v2_state_proof=op_stack_v2_state_proof, sushi_v2_state_proof=sushi_v2_state_proof)
        require(len(case.sources) == len({urllib.parse.urlsplit(source).hostname for source in case.sources}) == 2
                and len(case.prefetch_bulk_receipts) == 2, 'V3_FACTORY_DISTINCT_SOURCES')
    legacy_receipts_mode = 'per-tx' if factory_decoder else case.receipts_mode
    receipts_mode = case.receipts_mode if parser_acceptance_binary and all(case.prefetch_bulk_receipts) else legacy_receipts_mode
    if replay_directory is not None:
        manifest = replay_directory / 'capture.json'
        with manifest.open('rb') as stream:
            raw = stream.read((64 << 10) + 1)
        require(len(raw) <= 64 << 10, 'FACTORY_RPC_ARCHIVE_MANIFEST_SIZE')
        require(expected_capture_sha256 is None or hashlib.sha256(raw).hexdigest() == expected_capture_sha256,
                'FACTORY_RPC_ARCHIVE_MANIFEST_SHA256')
        archived = json.loads(raw, object_pairs_hook=unique_json_pairs)
        require(archived['scope'] == archive_scope
                and archived['creation_hash'] == case.creation_hash and archived['target_hash'] == case.quote_hash
                and archived['successor_hashes'] == list(case.quote_successors)
                and archived.get('case', None if factory_decoder else case_name) == case_name, 'FACTORY_RPC_ARCHIVE_CASE')
        if factory_decoder:
            captured_flags = archived['parser_flags']
            require(isinstance(captured_flags, dict) and captured_flags.keys() == factory_flags.keys()
                    and all(type(value) is bool for value in captured_flags.values())
                    and {key for key, enabled in captured_flags.items() if enabled}
                    <= V3_FACTORY_PROOF_OPTIONS.get(case_name, set()), 'V3_FACTORY_ARCHIVE_PROOF_SETTINGS')
            factory_flags = captured_flags
            pancake_v2_state_proof = factory_flags['pancake_v2_state_proof']
            pancake_v3_state_proof = factory_flags['pancake_v3_state_proof']
            op_stack_v2_state_proof = factory_flags['op_stack_v2_state_proof']
            sushi_v2_state_proof = factory_flags['sushi_v2_state_proof']
        captured_proof = archived['proof_rpc']
        proof_host_digest = captured_proof.get('host_sha256')
        proof_operator_pin = captured_proof.get('operator_sha256')
        archive_fields = {'archive_sha256', 'archive_source_host_sha256', 'archive_source_operator_sha256'}
        require(len(archive_fields.intersection(captured_proof)) in (0, len(archive_fields)),
                'FACTORY_FIXED_PROOF_ARCHIVE_SOURCE')
        if 'archive_sha256' in captured_proof:
            require(sealed_successors_case and captured_proof['enabled'] is True and proof_host_digest and proof_operator_pin,
                    'FACTORY_FIXED_PROOF_ARCHIVE_OPTIONS')
            proof_archive = fixed_proof_archive(replay_directory / FIXED_PROOF_ARCHIVE_NAME,
                                                captured_proof['archive_sha256'], case)
            require(proof_archive.source_host_sha256 == captured_proof['archive_source_host_sha256']
                    and proof_archive.source_operator_sha256 == captured_proof['archive_source_operator_sha256'],
                    'FACTORY_FIXED_PROOF_ARCHIVE_SOURCE')
        captured_batch_size = captured_proof['batch_size']
        if captured_batch_size is None:
            # Older CLI captures wrote null when the optional limit was unset.
            captured_batch_size = 0
        hashes = archived['rpc_sha256']
        require(type(archived['restart_owner']) is bool and type(captured_proof['enabled']) is bool
                and type(captured_proof['by_number']) is bool and type(captured_batch_size) is int
                and 0 <= captured_batch_size <= 256
                and (captured_proof['enabled'] or not (captured_proof['by_number'] or captured_batch_size))
                and (proof_host_digest is None
                     or captured_proof['enabled'] and isinstance(proof_host_digest, str) and len(proof_host_digest) == 64
                     and all(char in '0123456789abcdef' for char in proof_host_digest))
                and (proof_operator_pin is None
                     or proof_host_digest and isinstance(proof_operator_pin, str) and len(proof_operator_pin) == 64
                     and all(char in '0123456789abcdef' for char in proof_operator_pin))
                and (not factory_decoder or (not captured_batch_size
                     and (not captured_proof['enabled'] or any(factory_flags.values()))))
                and isinstance(hashes, list) and len(hashes) == len(case.sources) + int(captured_proof['enabled']),
                'FACTORY_RPC_ARCHIVE_SOURCES')
        probe_digests = probe_archive_digests(archived)
        probe_refresh_schedule = archived.get('probe_refresh_schedule')
        require(probe_refresh_schedule in (None, PROBE_HEAD_STEP_SCHEDULE), 'FACTORY_PROBE_REFRESH_SCHEDULE')
        case = replace(case, sources=archived_factory_sources(case, archived.get('rpc_source_hosts_sha256')))
        archived_receipts_mode = archived.get('receipts_mode', legacy_receipts_mode)
        require(archived_receipts_mode in (legacy_receipts_mode, receipts_mode), 'FACTORY_RPC_ARCHIVE_RECEIPTS_MODE')
        receipts_mode = archived_receipts_mode
        recorded = {source: factory_rpc_archive(replay_directory, archive_family, index, expected=hashes[index])
                    for index, source in enumerate(case.sources)}
        sealed_successors_digest = archived.get('sealed_successors_archive_sha256')
        if sealed_successors_digest is not None:
            require(sealed_successors_case and sealed_successors_digest == SLIPSTREAM_SUCCESSOR_ARCHIVE_SHA256,
                    'SLIPSTREAM_SUCCESSOR_ARCHIVE_BINDING')
            sealed = load_slipstream_successors(case)
            require(all(recorded[source].get(key) == expected
                        for source, blocks in sealed.items() for rows in blocks.values() for key, expected in rows.items()),
                    'SLIPSTREAM_SUCCESSOR_ARCHIVE_REPLAY')
        if 'sealed_prefix_archive_sha256' in archived:
            sealed_prefix_digest = archived['sealed_prefix_archive_sha256']
            check_sealed_prefix(case, recorded, sealed_prefix_digest, sealed_successors_digest)
        restart_owner = archived['restart_owner']
        if follow_router_binary:
            require(restart_owner is True, 'LFJ_FOLLOW_RESTART_REQUIRED')
            case = with_follow_factory(case, recorded, follow_factory_archive, follow_factory_sha256)
        proof_rpc = 'http://127.0.0.1' if captured_proof['enabled'] else None
        proof_rpc_block_number = captured_proof['by_number']
        proof_rpc_storage_batch_size = captured_batch_size
        if proof_rpc:
            proof_records = factory_rpc_archive(replay_directory, archive_family, len(case.sources), expected=hashes[-1])
    else:
        successor_count = len(case.quote_successors) if parser_only else len(successors)
        sealed = load_slipstream_successors(case) if sealed_successors_case else None
        if sealed is not None:
            sealed_successors_digest = SLIPSTREAM_SUCCESSOR_ARCHIVE_SHA256
            sealed_prefix_digest = base_fixed_prefix.ARCHIVE_SHA256
            for source, blocks in load_slipstream_prefix(case).items():
                sealed[source].update(blocks)
        recorded = (prefetch_receipts(replace(case, quote_height=case.quote_height + successor_count), sealed=sealed)
                    if case.prefetch_bulk_receipts else {})
    if factory_decoder:
        require(all(source[rpc_request_key('eth_chainId', [])] == hex(int(case.chain.split(':')[1]))
                    and source[rpc_request_key('eth_getBlockByNumber', ['0x0', False])]['hash'] == case.genesis
                    for source in recorded.values()), 'V3_FACTORY_ARCHIVE_CHAIN_IDENTITY')
    offline_miss = threading.Event()
    with ExitStack() as stack:
        sources = case.sources[::-1] if case.lfj_quote_inputs else case.sources
        readers = [proxy(stack, endpoint, lambda: height, recorded.get(endpoint), record_state=bool(case.lfj_quote_inputs),
                         retain_all=parser_only and replay_directory is None, offline=replay_directory is not None,
                         offline_miss=offline_miss)
                   for endpoint in sources]
        parser_cfg = config_for('chain-parser-go', out / 'parser', token, parser_port)
        parser_cfg['history']['enabled'] = False
        parser_cfg['startup']['max_tail_blocks'] = 8
        parser_cfg['journal'].update(
            poll_interval_ms=500 if follow_router_binary else 4000, request_timeout_ms=60000,
            raw_evidence=dict(max_bytes=256 << 20, max_records=5000, max_record_bytes=80 << 20),
        )
        parser_cfg['chains'] = [dict(
            base, rpc_urls=readers, block_integrity='known-evm-native-commitments-v2',
            receipts_mode=receipts_mode,
            native_proof=dict(max_bytes=64 << 20, max_headers=64, max_window_blocks=16,
                              max_transactions=4096, max_lookahead=32),
            provider_probe=dict(
                historical_height=case.probe_height, historical_hash=case.probe_hash,
                account='0x1111111111111111111111111111111111111111', timeout_ms=30000,
                interval_ms=250 if probe_refresh_schedule else 20000,
                max_backoff_ms=30000, max_age_ms=120000, max_providers=2,
            ),
            dynamic_catalog=dict(
                timeout_ms=120000 if slipstream or case.lfj_quote_inputs else 45000,
                max_candidates=16, max_pools=16, max_bytes=16 << 20,
                max_receipts=4096, max_logs=10000,
                sources=[case.factory],
            ),
            pools=[case.static_pool],
        )]
        if uniswap_v2_state_proof:
            parser_cfg['chains'][0]['uniswap_v2_state_proof'] = True
        if pancake_v2_state_proof:
            parser_cfg['chains'][0]['pancake_v2_state_proof'] = True
        if pancake_v3_state_proof:
            parser_cfg['chains'][0]['pancake_v3_state_proof'] = True
        if pancake_v3_swap_state:
            parser_cfg['chains'][0]['pancake_v3_swap_state'] = True
        if op_stack_v2_state_proof:
            parser_cfg['chains'][0]['op_stack_v2_state_proof'] = True
        if lfj_v21_state_proof:
            parser_cfg['chains'][0]['lfj_v21_state_proof'] = True
        if slipstream:
            parser_cfg['chains'][0]['slipstream_journal'] = True
        if slipstream_state_proof:
            parser_cfg['chains'][0]['slipstream_state_proof'] = True
        if sushi:
            parser_cfg['chains'][0]['sushiswap_v2_journal'] = True
        if sushi_v2_state_proof:
            parser_cfg['chains'][0]['sushiswap_v2_state_proof'] = True
        proof_options = dict(recorded=proof_records, retain_all=replay_directory is None,
                             offline=replay_directory is not None, offline_miss=offline_miss,
                             proof_archive=proof_archive) if parser_only else {}
        configure_proof_rpc(stack, parser_cfg['chains'][0], proof_rpc, lambda: height, proof_rpc_block_number,
                            proof_rpc_storage_batch_size, **proof_options)
        if polygon_v3 or factory_decoder == 'uniswap-v2-v3-swaps/1':
            parser_cfg['chains'][0]['uniswap_v3_journal'] = True
        if factory_decoder == 'op-stack-v2-v3-swaps/1':
            parser_cfg['chains'][0]['op_stack_swap_journal'] = True
        if factory_decoder == 'bsc-pancake-swaps/1':
            parser_cfg['chains'][0]['pancake_v3_journal'] = True
        if case.lfj_quote_inputs:
            parser_cfg['chains'][0]['lfj_v21_journal'] = True
        if case.expect_empty or case.lfj_quote_inputs or slipstream:
            parser_cfg['chains'][0]['rpc_retry'] = dict(max_attempts=4, base_backoff_ms=300, max_backoff_ms=2000,
                                                      attempt_timeout_ms=5000)
        probe_endpoints = []
        probe_processes = {}
        if parser_acceptance_binary:
            probe_endpoints = [dict(url=url, source_id=provider_id(source))
                               for url, source in zip(readers, sources, strict=True)]
            if proof_rpc:
                require(proof_host_digest is not None, 'FACTORY_PROBE_PROOF_SOURCE')
                probe_endpoints.append(dict(url=parser_cfg['chains'][0]['proof_rpc_url'],
                                            source_id='rpc-' + proof_host_digest[:24]))
            require(len({row['source_id'] for row in probe_endpoints}) == len(probe_endpoints),
                    'FACTORY_PROBE_DISTINCT_SOURCES')

        def start_parser(phase):
            if not parser_acceptance_binary:
                return start(stack, 'chain-parser-go', parser_cfg, out / 'parser', parser_binary)
            sources_file = out / f'probe-sources-{phase}.json'
            sources_file.write_text(json.dumps(dict(version=1, phase=phase, endpoints=probe_endpoints)) + '\n')
            audit_file = out / f'probe-audit-{phase}.json'
            transcript = probe_control_path(out, phase)
            mode = 'record'
            if replay_directory is not None:
                raw, _, _ = verify_probe_archive(probe_control_path(replay_directory, phase), phase, probe_digests[phase])
                # The child reads the checked bytes in the private output directory.
                transcript.write_bytes(raw)
                mode = 'replay'
            child = start(stack, 'chain-parser-go', parser_cfg, out / 'parser', parser_acceptance_binary,
                          arguments=(f'--probe-controls-{mode}', str(transcript),
                                     '--probe-controls-sources', str(sources_file), '--probe-controls-audit', str(audit_file),
                                     '--probe-controls-refresh-schedule', probe_refresh_schedule or ''))
            probe_processes[phase] = child, transcript, audit_file
            return child

        owner = start_parser('startup')
        active_owner = owner

        def set_head(target):
            nonlocal height
            if height == target:
                return
            height = target
            if probe_refresh_schedule:
                refresh_provider_at_head(active_owner, prefix, token, case.chain, height, recorded)

        initial = wait(owner, source_status, token, lambda state:
                       state.get('discovery', {}).get('baseline_boundary_height') == case.creation_height - 1)
        require(initial['catalog']['pool_count'] == 0, 'FACTORY_POOL_ALREADY_ADMITTED')
        scope_url = prefix + '/ensure-pool-scope'
        absent = read_http(scope_url, token, dict(pool_ids=[case.new_pool], expected_online_generation=1))
        require(absent['status'] == 404 and absent['body']['error'] == 'POOL_NOT_IN_ADMITTED_CATALOG',
                'FACTORY_POOL_ACCEPTED_BEFORE_CREATION')
        set_head(admission_tip)
        admitted = wait(owner, source_status, token, lambda state:
                        state.get('catalog', {}).get('ready')
                        and state['catalog']['pool_count'] == case.admitted_pool_count
                        and state.get('discovery', {}).get('covered_height') == case.creation_height,
                        timeout=240 if slipstream else 150)
        cursor = admitted['discovery']
        require(admitted['catalog']['anchor']['Hash'] == case.creation_hash
                and cursor['discovery_journal_seq'] == cursor['online_journal_seq']
                and cursor['pending_owner_records'] == cursor['queued_complete_blocks'] == 0,
                'FACTORY_ADMISSION_NOT_BOUND_TO_OWNER_COMMIT')
        if slipstream or factory_decoder:
            discovery = read_http(f"{prefix}/journal?after={cursor['online_journal_seq'] - 1}", token)
            require(discovery['status'] == 200 and len(discovery['body']) == 1, 'FACTORY_DISCOVERY_JOURNAL')
            batch = discovery['body'][0].get('normalized_facts') or {}
            require(all(fact['pool_id'] != case.new_pool for block in batch.get('blocks', [])
                        for fact in (*(block['swaps'] or []), *(block.get('liquidity') or []))),
                    'FACTORY_FACT_BEFORE_ADMISSION')
        generation = admitted['catalog']['fence']['Generation']
        scope = ensure_scope(scope_url, token, generation, pool_ids)
        ref = scope['snapshot_ref']
        require(scope['ready'] and set(scope['pool_ids']) == pool_ids
                and ref['block']['hash'] == case.creation_hash and ref['online_generation'] == generation + 1,
                'FACTORY_SCOPE_MISSING_COMMITTED_POOL')

        if parser_only:
            follower = None
            if follow_router_binary:
                router_cfg = config_for('dex-router', out / 'router', token, router_port)
                router_cfg['chains'] = [dict(base, rpc_urls=[], pools=[])]
                router_cfg['journal'].update(source_urls=[parser], source_auth_tokens={parser: token})
                child = start(stack, 'dex-router', router_cfg, out / 'router', follow_router_binary)
                follower = LFJRouterFollower(child, router, token, case.chain)

            def restart_parser(previous):
                nonlocal active_owner
                stop(owner)
                if follower:
                    follower.unavailable()
                restarted = start_parser('restart')
                active_owner = restarted
                qualified = wait(restarted, source_status, token, lambda state:
                                 state.get('catalog', {}).get('ready')
                                 and state['catalog']['anchor']['Hash'] == case.quote_hash
                                 and state['catalog']['pool_count'] == case.admitted_pool_count,
                                 timeout=240 if slipstream else 150)
                expanded = ensure_scope(scope_url, token, qualified['catalog']['fence']['Generation'], pool_ids)
                current = expanded['snapshot_ref']
                require(expanded['ready'] and set(expanded['pool_ids']) == pool_ids
                        and current['online_generation'] > previous['online_generation']
                        and current['journal_seq'] > previous['journal_seq'], 'FACTORY_RESTART_REUSED_FENCE')
                return restarted, dict(catalog=qualified['catalog'], scope=expanded)

            restart = restart_parser if restart_owner else None
            if factory_decoder:
                report = follow_v3_factory_owner(case, factory_decoder, prefix, token, scope, recorded, owner, set_head, restart)
            elif slipstream:
                report = follow_slipstream_owner(case, prefix, token, scope, recorded, owner, set_head, restart,
                                                 sealed_successors=sealed_successors_digest is not None,
                                                 sealed_prefix=sealed_prefix_digest is not None)
            else:
                report = follow_lfj_owner(case, prefix, token, scope, recorded, owner, set_head, restart,
                                          follower=follower)
            stack.close()
            if follower:
                require(hashlib.sha256(follow_router_binary.read_bytes()).hexdigest() == router_digest,
                        'LFJ_FOLLOW_ROUTER_BINARY_CHANGED')
                report['router_follow'].update(router_sha256=router_digest, capture_sha256=expected_capture_sha256,
                                               factory_archive_sha256=follow_factory_sha256,
                                               factory_code_sha256=case.static_pool['v3']['expected_factory_code_sha256'],
                                               parser_poll_ms=parser_cfg['journal']['poll_interval_ms'],
                                               router_poll_ms=router_cfg['journal']['poll_interval_ms'])
            require(not offline_miss.is_set(), 'FACTORY_RPC_ARCHIVE_UNRECORDED_REQUEST')
            if parser_acceptance_binary:
                probe_audits = {}
                for phase, (child, transcript, audit_file) in probe_processes.items():
                    _, digest, recorded_count = verify_probe_archive(transcript, phase, probe_digests.get(phase))
                    probe_audits[phase] = check_probe_audit(audit_file, phase, child, recorded_count,
                                                          replay_directory is not None)
                    probe_digests[phase] = digest
                report.update(probe_controls_sha256=probe_digests, probe_control_audits=probe_audits,
                              probe_refresh_schedule=probe_refresh_schedule or 'startup-only')
            report.update(mode='parser-only', initial=initial, absent=absent, admission=admitted, scope=scope,
                          case=case_name, replayed_rpc_evidence=replay_directory is not None,
                          rpc_source_hosts_sha256=factory_source_hosts(case.sources),
                          dedicated_proof_rpc=bool(proof_rpc), dedicated_proof_rpc_host_sha256=proof_host_digest,
                          dedicated_proof_rpc_operator_sha256=proof_operator_pin,
                          verified_pools=[dict(pool_id=pool['pool_id'], protocol=pool['protocol'],
                                               role='discovered' if pool['pool_id'] == case.new_pool else 'existing')
                                          for pool in report['created']['pools']])
            if sealed_successors_digest is not None:
                report['sealed_successors_archive_sha256'] = sealed_successors_digest
            if sealed_prefix_digest is not None:
                report['sealed_prefix_archive_sha256'] = sealed_prefix_digest
            if proof_archive is not None:
                report.update(fixed_proof_archive_sha256=proof_archive.sha256,
                              fixed_proof_archive_source_host_sha256=proof_archive.source_host_sha256,
                              fixed_proof_archive_source_operator_sha256=proof_archive.source_operator_sha256)
            if replay_directory is None:
                captures = [recorded[source].copy() for source in case.sources]
                if proof_rpc:
                    captures.append(proof_records.copy())
                bundle = dict(scope=archive_scope, case=case_name, creation_hash=case.creation_hash,
                              target_hash=case.quote_hash, successor_hashes=case.quote_successors, restart_owner=restart_owner,
                              receipts_mode=receipts_mode,
                              rpc_source_hosts_sha256=report['rpc_source_hosts_sha256'],
                              rpc_sha256=[factory_rpc_archive(out, archive_family, index, responses=rows)
                                          for index, rows in enumerate(captures)],
                              proof_rpc=dict(enabled=bool(proof_rpc), by_number=proof_rpc_block_number,
                                             batch_size=proof_rpc_storage_batch_size, host_sha256=proof_host_digest,
                                             operator_sha256=proof_operator_pin))
                if proof_archive is not None:
                    (out / FIXED_PROOF_ARCHIVE_NAME).write_bytes(proof_archive.raw)
                    bundle['proof_rpc'].update(archive_sha256=proof_archive.sha256,
                                               archive_source_host_sha256=proof_archive.source_host_sha256,
                                               archive_source_operator_sha256=proof_archive.source_operator_sha256)
                if factory_decoder:
                    bundle['parser_flags'] = factory_flags
                if sealed_successors_digest is not None:
                    bundle['sealed_successors_archive_sha256'] = sealed_successors_digest
                if sealed_prefix_digest is not None:
                    bundle['sealed_prefix_archive_sha256'] = sealed_prefix_digest
                if probe_digests:
                    bundle['probe_controls_sha256'] = probe_digests
                    bundle['probe_refresh_schedule'] = probe_refresh_schedule
                (out / 'capture.json').write_text(json.dumps(bundle, indent=2) + '\n')
            (out / 'report.json').write_text(json.dumps(report, indent=2) + '\n')
            return

        router_cfg = config_for('dex-router', out / 'router', token, router_port)
        router_cfg['chains'] = [dict(base, rpc_urls=[], pools=[])]
        router_cfg['journal'].update(source_urls=[parser], source_auth_tokens={parser: token})
        quote_process = start(stack, 'dex-router', router_cfg, out / 'router', router_binary)
        if not case.lfj_quote_inputs:
            height = admission_tip if case.settlement_heads else case.quote_height
        def open_scope(state):
            return next((chain for chain in state.get('chains', []) if chain['chainKey'] == case.chain), {})

        def ready_on_block(chain):
            available_pool_ids = pool_ids - {case.new_pool} if case.expect_empty else pool_ids
            return (
                chain.get('ready') and chain['snapshotRef']['block']['hash'] == case.quote_hash
                and {pool['poolId'] for pool in chain['pools']} == pool_ids
                and {pool['poolId'] for pool in chain['pools'] if pool['available']} == available_pool_ids
            )

        options_url = router + '/v1/quote-options'

        def publish_successor(successor, previous):
            nonlocal height
            key = rpc_request_key('eth_getBlockByNumber', [hex(successor.quote_height), False])
            for endpoint in case.sources:
                header = recorded[endpoint][key]
                require(header['hash'] == successor.quote_hash
                        and header['parentHash'] == previous['block']['hash'],
                        'FACTORY_SUCCESSOR_PARENT')
            height = successor.quote_height
            options = wait(quote_process, options_url, token, lambda state:
                           open_scope(state).get('ready')
                           and open_scope(state)['snapshotRef']['block']['hash'] == successor.quote_hash)
            current = open_scope(options)['snapshotRef']
            require(current['block']['number_or_slot'] == successor.quote_height
                    and current['block']['parent_hash'] == previous['block']['hash']
                    and current['online_generation'] == previous['online_generation']
                    and current['journal_seq'] == previous['journal_seq'] + 1,
                    'FACTORY_SUCCESSOR_FENCE')
            if slipstream:
                response = read_http(f"{prefix}/journal?after={previous['journal_seq']}", token)
                require(response['status'] == 200 and len(response['body']) == 1, 'SLIPSTREAM_SUCCESSOR_JOURNAL')
                record, = response['body']
                batch = record.get('normalized_facts') or {}
                require(record['reference'] == current
                        and fact_decoder_base(batch.get('decoder_version', '')) == 'base-slipstream-swaps/1'
                        and len(batch.get('blocks', [])) == 1 and batch['blocks'][0]['block'] == current['block']
                        and any(p['pool_id'] == case.new_pool and p['protocol'] == 'aerodrome-slipstream-context'
                                for p in record['pools']), 'SLIPSTREAM_SUCCESSOR_FACT_SCOPE')
                expected = [dict(swap, pool_id=case.new_pool, token0=case.new_token, token1=case.base_token,
                                 event_id=f"{case.chain}/{successor.quote_hash}/{swap['tx_index']}/{swap['log_index']}")
                            for height, swap in case.expected_slipstream_swaps if height == successor.quote_height]
                observed = [{field: value for field, value in swap.items() if field != 'concentrated'}
                            for swap in batch['blocks'][0]['swaps'] if swap['pool_id'] == case.new_pool]
                require(observed == expected, 'SLIPSTREAM_SUCCESSOR_SWAP_FACTS')
            if sushi or polygon_v3:
                response = read_http(f"{prefix}/journal?after={previous['journal_seq']}", token)
                require(response['status'] == 200 and len(response['body']) == 1, 'V2_V3_SUCCESSOR_JOURNAL')
                record, = response['body']
                batch = record.get('normalized_facts') or {}
                decoder = 'arbitrum-sushiswap-v2-swaps/1' if sushi else 'uniswap-v2-v3-swaps/1'
                require(record['reference'] == current and fact_decoder_base(batch.get('decoder_version', '')) == decoder
                        and len(batch.get('blocks', [])) == 1 and batch['blocks'][0]['block'] == current['block']
                        and {p['pool_id']: p['protocol'] for p in record['pools']}
                        == {case.static_pool['id']: case.static_pool['protocol'], case.new_pool: 'uniswap-v3'},
                        'V2_V3_SUCCESSOR_FACT_SCOPE')
            if case.lfj_quote_inputs:
                response = read_http(f"{prefix}/journal?after={previous['journal_seq']}", token)
                require(response['status'] == 200 and len(response['body']) == 1, 'LFJ_SUCCESSOR_JOURNAL')
                record, = response['body']
                batch = record.get('normalized_facts') or {}
                require(record['reference'] == current
                        and fact_decoder_base(batch.get('decoder_version', '')) == 'avalanche-lfj-v21-settled-swaps/2'
                        and len(batch.get('blocks', [])) == 1 and batch['blocks'][0]['block'] == current['block']
                        and any(p['pool_id'] == case.new_pool and p['protocol'] == 'lfj-lb-v21'
                                for p in record['pools']), 'LFJ_SUCCESSOR_FACT_SCOPE')
            return current

        def recover_scope(previous):
            stop(owner)
            wait(quote_process, options_url, token, lambda state: not open_scope(state).get('ready'), timeout=30)
            withdrawn = exact_in(router, token, case, case.base_token, case.new_token, case.sell_amount, 1)
            require(withdrawn['status'] == 503 and withdrawn['body']['error'] == 'CHAIN_NOT_READY',
                    'FACTORY_QUOTE_SERVED_AFTER_OWNER_SHUTDOWN')
            restarted = start(stack, 'chain-parser-go', parser_cfg, out / 'parser', parser_binary)
            timeout = 240 if slipstream or case.lfj_quote_inputs else 150
            qualified = wait(restarted, source_status, token, lambda state:
                             state.get('catalog', {}).get('ready')
                             and state['catalog']['anchor']['Hash'] == case.quote_hash
                             and state['catalog']['pool_count'] >= case.admitted_pool_count,
                             timeout=timeout)
            recovery_generation = qualified['catalog']['fence']['Generation']
            expanded = ensure_scope(scope_url, token, recovery_generation, pool_ids)
            recovered = wait(quote_process, options_url, token, lambda state: ready_on_block(open_scope(state)),
                             timeout=timeout)
            current = open_scope(recovered)['snapshotRef']
            require(current == expanded['snapshot_ref'] and set(expanded['pool_ids']) == pool_ids
                    and current['online_generation'] > previous['online_generation']
                    and current['journal_seq'] > previous['journal_seq'],
                    'FACTORY_RESTART_REUSED_FENCE')
            return dict(withdrawn=withdrawn, catalog=qualified['catalog'], scope=expanded)

        if case.lfj_quote_inputs:
            def check_funded_quotes(block_case, references, snapshot):
                mixed = check_lfj_quotes(router, token, block_case, references[:2])
                direct = check_lfj_quotes(router, token, block_case, references[2:])
                require(mixed['exact_in'][0]['snapshotRef'] == direct['exact_in'][0]['snapshotRef']
                        == snapshot, 'LFJ_QUOTE_SNAPSHOT_CHANGED')
                return dict(mixed, direct_quotes=direct)

            def published(chain, target, block_hash, seq):
                snapshot = chain.get('snapshotRef') or {}
                return (chain.get('ready') and snapshot['block']['number_or_slot'] == target
                        and snapshot['block']['hash'] == block_hash
                        and snapshot['online_generation'] == ref['online_generation']
                        and snapshot['journal_seq'] == seq
                        and {pool['poolId'] for pool in chain['pools']} == pool_ids)

            chain = open_scope(wait(quote_process, options_url, token, lambda state:
                                    published(open_scope(state), case.creation_height, case.creation_hash,
                                              ref['journal_seq'])))
            created = next(pool for pool in chain['pools'] if pool['poolId'] == case.new_pool)
            require(created['unavailableReason'] == 'LFJ_NO_REACHABLE_LIQUIDITY' and not created['directions'],
                    'UNFUNDED_LFJ_DIRECTIONS_EXPOSED')
            for target in range(case.creation_height + 1, case.quote_height + 1):
                seq = ref['journal_seq'] + target - case.creation_height
                key = rpc_request_key('eth_getBlockByNumber', [hex(target), False])
                hashes = {recorded[endpoint][key]['hash'] for endpoint in case.sources}
                require(len(hashes) == 1, 'LFJ_BLOCK_CAPTURE_DISAGREEMENT')
                block_hash = hashes.pop()
                height = target
                wait(quote_process, options_url, token, lambda state:
                     published(open_scope(state), target, block_hash, seq))
            options = wait(quote_process, options_url, token, lambda state: ready_on_block(open_scope(state)))
            current = open_scope(options)['snapshotRef']
            quotes = check_funded_quotes(case, lfj_witness, current)
            report = dict(initial=initial, admission=admitted, scope=scope, quote_options=options, **quotes,
                          quote_reference_source_count=len(reference_sources),
                          consecutive_blocks=case.quote_height - case.creation_height)
            if lfj_v21_state_proof:
                report['lfj_v21_state_proof'] = True
                report['dedicated_proof_rpc'] = bool(proof_rpc)
                report['proof_rpc_block_number'] = proof_rpc_block_number
            if restart_owner:
                recovery = recover_scope(current)
                current = recovery['scope']['snapshot_ref']
                restored = check_funded_quotes(case, lfj_witness, current)
                report['restart'] = dict(recovery, **restored)
            if successors:
                report['successors'] = []
            for successor, witness in successors:
                current = publish_successor(successor, current)
                quotes = check_funded_quotes(successor, witness, current)
                report['successors'].append(dict(snapshot=current, **quotes))
            write_window_report(out, report)
            return
        options = wait(quote_process, options_url, token, lambda state: ready_on_block(open_scope(state)))
        if case.expect_empty:
            require(open_scope(options)['snapshotRef'] == ref, 'UNFUNDED_FACTORY_SCOPE_CHANGED')
            pool = next(pool for pool in open_scope(options)['pools'] if pool['poolId'] == case.new_pool)
            empty_reason = 'V2_NO_LIQUIDITY' if sushi else 'LFJ_NO_REACHABLE_LIQUIDITY'
            require(pool['unavailableReason'] == empty_reason and not pool['directions'],
                    'UNFUNDED_FACTORY_DIRECTIONS_EXPOSED')
            rejected_quotes = []
            for sell, buy in ((case.base_token, case.new_token), (case.new_token, case.base_token)):
                absent_route = exact_in(router, token, case, sell, buy, case.sell_amount, 2)
                require(absent_route['status'] == 404 and absent_route['body']['error'] == 'NO_ROUTE',
                        'UNFUNDED_FACTORY_QUOTED')
                rejected_quotes.append(dict(sell_token=sell, buy_token=buy, response=absent_route))
            qualified = wait(owner, source_status, token, lambda state:
                             state.get('catalog', {}).get('ready') and state['catalog']['pool_count'] == 1
                             and state['catalog']['fence']['Generation'] == ref['online_generation'],
                             timeout=90)
            report = dict(initial=initial, absent=absent, admission=admitted, scope=scope, quote_options=options,
                          rejected_quotes=rejected_quotes, qualified=qualified)
            if sushi_v2_state_proof:
                report['sushiswap_v2_state_proof'] = True
                report['dedicated_proof_rpc'] = bool(proof_rpc)
                report['proof_rpc_block_number'] = proof_rpc_block_number
            write_window_report(out, report)
            return
        forward = quote(router, token, case, case.base_token, case.new_token, case.sell_amount, forward_amount)
        reverse = quote(router, token, case, case.new_token, case.base_token, forward['grossBuyAmount'], reverse_amount)
        require(forward['snapshotRef'] == reverse['snapshotRef']
                and forward['snapshotRef']['block']['hash'] == case.quote_hash, 'FACTORY_QUOTE_SNAPSHOT_CHANGED')
        report = dict(initial=initial, absent=absent, admission=admitted, scope=scope, quote_options=options,
                      forward=forward, reverse=reverse, authority='fixed public RPC, local HTTP journal',
                      rpc_source_count=len(case.sources))
        if uniswap_v2_state_proof:
            report['uniswap_v2_state_proof'] = True
        if pancake_v2_state_proof:
            report['pancake_v2_state_proof'] = True
        if pancake_v3_state_proof:
            report['pancake_v3_state_proof'] = True
        if pancake_v3_swap_state:
            report['pancake_v3_swap_state'] = check_pancake_swap_state(
                prefix, token, case, forward['snapshotRef'], reference_sources,
            )
        pancake_previous = report.get('pancake_v3_swap_state')
        if op_stack_v2_state_proof:
            report['op_stack_v2_state_proof'] = True
        if lfj_v21_state_proof:
            report['lfj_v21_state_proof'] = True
        if slipstream_state_proof:
            report['slipstream_state_proof'] = True
        if sushi_v2_state_proof:
            report['sushiswap_v2_state_proof'] = True
        if proof_rpc:
            report['dedicated_proof_rpc'] = True
            report['proof_rpc_block_number'] = proof_rpc_block_number
        if direct_static_reference is not None:
            report[static_quote_field] = check_static_pool_quotes(
                router, token, case, forward['snapshotRef'], direct_static_reference,
            )
        if exact_out is not None:
            report['exact_out'] = check_direct_exact_out(
                router, token, case, forward['snapshotRef'], forward_amount, reverse_amount, exact_out,
            )
            if case.factory['version'] in ('velodrome-v2', 'aerodrome-v2'):
                check_discovered_volatile_quotes(case, report, exact_out)
                report['quote_reference_source_count'] = len(reference_sources)
                report['quote_reference_hosts_sha256'] = factory_source_hosts(reference_sources)
        if mixed is not None:
            report['cross_dex'] = check_cross_dex(
                router, token, case, forward['snapshotRef'], mixed, static_token, forward['grossBuyAmount'],
            )
            report['cross_dex']['reference_source_count'] = len(reference_sources)
            if mixed_exact_out is not None:
                report['mixed_exact_out'] = check_cross_dex_exact_out(
                    router, token, case, forward['snapshotRef'], mixed_exact_out, static_token,
                )
        current = forward['snapshotRef']
        if restart_owner:
            recovery = recover_scope(forward['snapshotRef'])
            current = recovery['scope']['snapshot_ref']
            restored = quote(router, token, case, case.base_token, case.new_token, case.sell_amount, forward_amount)
            restored_reverse = quote(router, token, case, case.new_token, case.base_token,
                                     forward_amount, reverse_amount)
            require(restored['snapshotRef'] == restored_reverse['snapshotRef'] == current,
                    'FACTORY_RESTART_QUOTES_CHANGED_SNAPSHOT')
            report['restart'] = dict(recovery, forward=restored, reverse=restored_reverse)
            if pancake_v3_swap_state:
                report['restart']['pancake_v3_swap_state'] = check_pancake_swap_state(
                    prefix, token, case, current, reference_sources,
                )
                pancake_previous = report['restart']['pancake_v3_swap_state']
            if exact_out is not None:
                report['restart']['exact_out'] = check_direct_exact_out(
                    router, token, case, current, forward_amount, reverse_amount, exact_out,
                )
                if case.factory['version'] in ('velodrome-v2', 'aerodrome-v2'):
                    check_discovered_volatile_quotes(case, report['restart'], exact_out)
            if direct_static_reference is not None:
                report['restart'][static_quote_field] = check_static_pool_quotes(
                    router, token, case, current, direct_static_reference,
                )
            if mixed is not None:
                report['restart']['cross_dex'] = check_cross_dex(
                    router, token, case, current, mixed, static_token, restored['grossBuyAmount'],
                )
                if mixed_exact_out is not None:
                    report['restart']['mixed_exact_out'] = check_cross_dex_exact_out(
                        router, token, case, current, mixed_exact_out, static_token,
                    )
        if successors:
            report['successors'] = []
        for successor, reverse_input, exact_in_amounts, exact_out_amounts in successors:
            next_ref = publish_successor(successor, current)
            quotes = check_cross_dex(
                router, token, successor, next_ref, exact_in_amounts, static_token, reverse_input,
            )
            exact_out_quotes = check_cross_dex_exact_out(
                router, token, successor, next_ref, exact_out_amounts, static_token,
            )
            verified = dict(snapshot=next_ref, exact_in=quotes, exact_out=exact_out_quotes)
            if pancake_v3_swap_state:
                verified['pancake_v3_swap_state'] = check_pancake_swap_state(
                    prefix, token, successor, next_ref, reference_sources,
                )
                verified['pancake_v3_protocol_fee_transition'] = check_pancake_protocol_fee_transition(
                    recorded, pancake_previous, verified['pancake_v3_swap_state'],
                )
                pancake_previous = verified['pancake_v3_swap_state']
            if successor.quote_height in direct_static_successors:
                verified[static_quote_field] = check_static_pool_quotes(
                    router, token, successor, next_ref, direct_static_successors[successor.quote_height],
                )
            if successor.quote_height in successor_direct:
                direct_forward, direct_reverse, direct_exact_out = successor_direct[successor.quote_height]
                forward_quote = quote(router, token, successor, successor.base_token, successor.new_token,
                                      successor.sell_amount, direct_forward)
                reverse_quote = quote(router, token, successor, successor.new_token, successor.base_token,
                                      direct_forward, direct_reverse)
                require(forward_quote['snapshotRef'] == reverse_quote['snapshotRef'] == next_ref,
                        'FACTORY_SUCCESSOR_DIRECT_SNAPSHOT')
                verified['direct_exact_in'] = [forward_quote, reverse_quote]
                verified['direct_exact_out'] = check_direct_exact_out(
                    router, token, successor, next_ref, direct_forward, direct_reverse, direct_exact_out,
                )
            report['successors'].append(verified)
            current = next_ref
        write_window_report(out, report)


if __name__ == '__main__':
    args = argparse.ArgumentParser(description=__doc__)
    lfj_cases = ('avalanche-lfj-quote', 'avalanche-lfj-v3', 'avalanche-lfj-settled-window')
    slipstream_window = 'slipstream-proof-window'
    args.add_argument('--case', choices=(*CASES, 'bsc', *lfj_cases, *V2_WINDOWS, slipstream_window), default='ethereum')
    args.add_argument('--parser-bin', type=Path)
    args.add_argument('--parser-acceptance-bin', type=Path,
                      help='record or replay the normal owner capability challenges in parser-only mode')
    args.add_argument('--router-bin', type=Path)
    args.add_argument('--follow-router-bin', type=Path,
                      help='also verify every Avalanche owner view with this Router during pinned offline replay')
    args.add_argument('--follow-factory-archive', type=Path, help='Avalanche per-block V3 factory code observations')
    args.add_argument('--follow-factory-sha256', help='independent SHA-256 of the V3 factory archive')
    args.add_argument('--parser-only', action='store_true',
                      help='verify supported fixed discovery windows through the Go Parser without live quote RPCs')
    args.add_argument('--restart-owner', action='store_true',
                      help='verify catalog replay and authenticated scope recovery after parser restart')
    args.add_argument('--capture-directory', type=Path, help='retain the report and raw evidence in a new directory')
    args.add_argument('--replay-directory', type=Path, help='re-run a parser-only capture from retained RPC responses')
    args.add_argument('--expected-capture-sha256', help='expected SHA-256 of replayed capture.json')
    args.add_argument('--fixed-proof-archive', type=Path, help='pinned Base fixed-window eth_getProof responses')
    args.add_argument('--fixed-proof-archive-sha256', help='independent SHA-256 of the Base proof archive')
    args.add_argument('--lfj-rpc-replay', type=Path, help='replay fixed-block LFJ state calls captured by the Go acceptance test')
    args.add_argument('--uniswap-v2-state-proof', action='store_true',
                      help='read static and discovered Ethereum Uniswap V2 pools from same-block state proofs')
    args.add_argument('--pancake-v2-state-proof', action='store_true',
                      help='read BNB Smart Chain Pancake V2 pools from same-block state proofs')
    args.add_argument('--pancake-v3-state-proof', action='store_true',
                      help='verify discovered BNB Smart Chain Pancake V3 pools against same-block state proofs')
    args.add_argument('--pancake-v3-swap-state', action='store_true',
                      help='also compare proven Pancake V3 fee and Oracle state with same-block public getters')
    args.add_argument('--op-stack-v2-state-proof', action='store_true',
                      help='derive Aerodrome and Velodrome V2 pool state from same-block state proofs')
    args.add_argument('--lfj-v21-state-proof', action='store_true',
                      help='read Avalanche LFJ v2.1 pools from the native execution state root')
    args.add_argument('--slipstream-state-proof', action='store_true',
                      help='verify Base Slipstream pool state against the native execution state root')
    args.add_argument('--sushiswap-v2-state-proof', action='store_true',
                      help='read Arbitrum SushiSwap V2 reserves from native account proofs')
    args.add_argument('--proof-rpc-block-number', action='store_true',
                      help='send the pinned block number to the dedicated proof RPC')
    args.add_argument('--proof-rpc-storage-batch-size', type=int,
                      help='limit storage keys per request to a dedicated Avalanche LFJ proof RPC (1–256)')
    opts = args.parse_args()
    if not ((opts.follow_router_bin is None) == (opts.follow_factory_archive is None)
            == (opts.follow_factory_sha256 is None)):
        args.error('--follow-router-bin, --follow-factory-archive and --follow-factory-sha256 must be used together')
    if opts.follow_router_bin and not (opts.follow_router_bin.is_file() and opts.case == 'avalanche-lfj-follow'
                                       and opts.parser_only and opts.replay_directory and opts.expected_capture_sha256):
        args.error('--follow-router-bin requires a file and pinned avalanche-lfj-follow --parser-only replay')
    parser_only_cases = {'avalanche-lfj-follow': ('--lfj-v21-state-proof', opts.lfj_v21_state_proof),
                         'slipstream-swaps-follow': ('--slipstream-state-proof', opts.slipstream_state_proof)}
    if opts.parser_acceptance_bin and (not opts.parser_only or opts.parser_bin or not opts.parser_acceptance_bin.is_file()):
        args.error('--parser-acceptance-bin requires a file and --parser-only without --parser-bin')
    if opts.parser_only:
        if opts.router_bin or opts.case not in parser_only_cases and opts.case not in V3_FACTORY_PARSER_DECODERS:
            args.error('--parser-only requires a supported fixed discovery window without --router-bin')
        if opts.case in parser_only_cases:
            proof_option, proof_enabled = parser_only_cases[opts.case]
            if not proof_enabled:
                args.error(f'--parser-only with --case {opts.case} requires {proof_option}')
        elif opts.pancake_v3_swap_state:
            args.error('--pancake-v3-swap-state requires the independent state comparison outside --parser-only')
        elif opts.replay_directory and any((opts.pancake_v2_state_proof, opts.pancake_v3_state_proof,
                                          opts.op_stack_v2_state_proof, opts.sushiswap_v2_state_proof)):
            args.error('--replay-directory restores the V3 factory proof settings from the capture')
    if opts.replay_directory and (not opts.parser_only or opts.proof_rpc_block_number
                                  or opts.proof_rpc_storage_batch_size is not None or opts.restart_owner):
        args.error('--replay-directory requires --parser-only and uses the captured restart and proof settings')
    if opts.replay_directory and not opts.parser_acceptance_bin:
        args.error('--replay-directory requires --parser-acceptance-bin')
    if opts.expected_capture_sha256 is not None and opts.replay_directory is None:
        args.error('--expected-capture-sha256 requires --replay-directory')
    if opts.uniswap_v2_state_proof and opts.case != 'ethereum':
        args.error('--uniswap-v2-state-proof requires --case ethereum')
    if opts.pancake_v3_state_proof and opts.case not in ('bsc-v3', 'bsc-v3-recovery', 'bsc-v3-follow'):
        args.error('--pancake-v3-state-proof requires a Pancake V3 factory discovery scope')
    if opts.pancake_v3_swap_state and not opts.pancake_v3_state_proof:
        args.error('--pancake-v3-swap-state requires --pancake-v3-state-proof')
    if opts.lfj_v21_state_proof and opts.case not in ('avalanche-lfj-settled-window', 'avalanche-lfj-discovery',
                                                      'avalanche-lfj-funded', 'avalanche-lfj-follow'):
        args.error('--lfj-v21-state-proof requires an Avalanche LFJ case with native commitments')
    if opts.slipstream_state_proof and opts.case not in ('slipstream', 'slipstream-follow', 'slipstream-swaps-follow', slipstream_window):
        args.error('--slipstream-state-proof requires a Base Slipstream discovery scope')
    if opts.case == slipstream_window and not opts.slipstream_state_proof:
        args.error('the Slipstream proof window requires --slipstream-state-proof')
    if opts.sushiswap_v2_state_proof and not opts.case.startswith('arbitrum-sushi-v2'):
        args.error('--sushiswap-v2-state-proof requires an Arbitrum SushiSwap V2 case')
    proof_enabled = any((opts.uniswap_v2_state_proof, opts.pancake_v2_state_proof, opts.pancake_v3_state_proof,
                         opts.op_stack_v2_state_proof, opts.lfj_v21_state_proof, opts.slipstream_state_proof,
                         opts.sushiswap_v2_state_proof))
    proof_rpc = os.environ.get('XONE_EVM_STATE_PROOF_RPC', '').strip() if proof_enabled else ''
    if not proof_rpc and opts.sushiswap_v2_state_proof:
        proof_rpc = os.environ.get('XONE_ARBITRUM_STATE_PROOF_RPC', '').strip()
    if (opts.fixed_proof_archive is None) != (opts.fixed_proof_archive_sha256 is None):
        args.error('--fixed-proof-archive and --fixed-proof-archive-sha256 must be provided together')
    if opts.fixed_proof_archive is not None and (opts.case != 'slipstream-swaps-follow' or not opts.parser_only
            or not opts.parser_acceptance_bin or opts.replay_directory or not proof_rpc):
        args.error('a fixed proof archive requires the Base parser-only capture and an ordinary dedicated RPC')
    if opts.proof_rpc_block_number and not proof_rpc:
        args.error('--proof-rpc-block-number requires a state proof option and a dedicated proof RPC')
    if opts.proof_rpc_storage_batch_size is not None and (
            not opts.lfj_v21_state_proof or not proof_rpc or not 1 <= opts.proof_rpc_storage_batch_size <= 256):
        args.error('--proof-rpc-storage-batch-size requires an LFJ state proof case, a dedicated proof RPC and a size from 1 to 256')
    if opts.op_stack_v2_state_proof:
        candidate = CASES.get(opts.case)
        factory_version = {'evm:8453': 'aerodrome-v2', 'evm:10': 'velodrome-v2'}.get(candidate.chain) if candidate else None
        if not factory_version or not (
                candidate.factory['version'] == factory_version
                or candidate.static_pool['protocol'] in (factory_version + '-stable', factory_version + '-volatile')):
            args.error('--op-stack-v2-state-proof requires an Aerodrome or Velodrome V2 discovery scope')
    if opts.lfj_rpc_replay and opts.case not in lfj_cases[:2]:
        args.error('--lfj-rpc-replay requires an Avalanche LFJ quote case')
    quote_sources = None
    if opts.case in ('bsc', 'bsc-v3'):
        primary = CASES['bsc-single-source' if opts.case == 'bsc' else opts.case]
        witness = os.environ.get('XONE_BSC_WITNESS_RPC', '').strip()
        if not witness or witness in primary.sources:
            args.error(f'--case {opts.case} requires a distinct archival XONE_BSC_WITNESS_RPC')
        case = replace(primary, sources=(*primary.sources, witness))
        if opts.case == 'bsc-v3':
            quote_witness = os.environ.get('XONE_BSC_QUOTE_WITNESS_RPC', '').strip()
            if quote_witness:
                if quote_witness in primary.sources:
                    args.error('XONE_BSC_QUOTE_WITNESS_RPC must differ from the primary RPC')
                quote_sources = (*primary.sources, quote_witness)
    elif opts.case in (*lfj_cases, *V2_WINDOWS):
        if opts.restart_owner:
            args.error('--restart-owner requires a factory discovery case')
        if opts.pancake_v2_state_proof:
            args.error('--pancake-v2-state-proof requires a Pancake V2 factory discovery scope')
    elif opts.case != slipstream_window:
        case = CASES[opts.case]
        if case.expect_empty and opts.restart_owner:
            args.error('--restart-owner requires a case with quotable pools')
    if opts.pancake_v2_state_proof and (opts.case == slipstream_window or case.chain != 'evm:56' or 'pancake-v2' not in
                                      (case.factory['version'], case.static_pool['protocol'])):
        args.error('--pancake-v2-state-proof requires a Pancake V2 factory discovery scope')
    if opts.capture_directory is not None:
        output = opts.capture_directory.resolve()
        output.mkdir(mode=0o700)
        workspace = nullcontext(output)
        print(f'Acceptance evidence: {output}', flush=True)
    else:
        workspace = tempfile.TemporaryDirectory(prefix='xone-r02-public-factory-')
    with workspace as output:
        parser_binary = opts.parser_bin and opts.parser_bin.resolve()
        parser_acceptance_binary = opts.parser_acceptance_bin and opts.parser_acceptance_bin.resolve()
        router_binary = opts.router_bin and opts.router_bin.resolve()
        if opts.case == slipstream_window:
            run_slipstream_proof_window(Path(output), parser_binary, router_binary, proof_rpc,
                                        opts.proof_rpc_block_number, opts.restart_owner)
        elif opts.case in V2_WINDOWS:
            run_v2_window(Path(output), parser_binary, router_binary, V2_WINDOWS[opts.case],
                          sushi_v2_state_proof=opts.sushiswap_v2_state_proof, proof_rpc=proof_rpc,
                          proof_rpc_block_number=opts.proof_rpc_block_number)
        elif opts.case in lfj_cases:
            run_lfj_quote(Path(output), parser_binary, router_binary, opts.lfj_rpc_replay,
                          mixed=opts.case == 'avalanche-lfj-v3', settled=opts.case == 'avalanche-lfj-settled-window',
                          lfj_v21_state_proof=opts.lfj_v21_state_proof, proof_rpc=proof_rpc,
                          proof_rpc_block_number=opts.proof_rpc_block_number,
                          proof_rpc_storage_batch_size=opts.proof_rpc_storage_batch_size)
        else:
            run(Path(output), parser_binary, router_binary, case, restart_owner=opts.restart_owner,
                quote_sources=quote_sources, uniswap_v2_state_proof=opts.uniswap_v2_state_proof,
                pancake_v2_state_proof=opts.pancake_v2_state_proof,
                pancake_v3_state_proof=opts.pancake_v3_state_proof,
                pancake_v3_swap_state=opts.pancake_v3_swap_state,
                op_stack_v2_state_proof=opts.op_stack_v2_state_proof,
                lfj_v21_state_proof=opts.lfj_v21_state_proof,
                slipstream_state_proof=opts.slipstream_state_proof,
                sushi_v2_state_proof=opts.sushiswap_v2_state_proof, proof_rpc=proof_rpc,
                proof_rpc_block_number=opts.proof_rpc_block_number,
                proof_rpc_storage_batch_size=opts.proof_rpc_storage_batch_size,
                parser_only=opts.parser_only, replay_directory=opts.replay_directory, case_name=opts.case,
                parser_acceptance_binary=parser_acceptance_binary,
                expected_capture_sha256=opts.expected_capture_sha256, proof_archive_path=opts.fixed_proof_archive,
                proof_archive_sha256=opts.fixed_proof_archive_sha256,
                follow_router_binary=opts.follow_router_bin and opts.follow_router_bin.resolve(),
                follow_factory_archive=opts.follow_factory_archive, follow_factory_sha256=opts.follow_factory_sha256)
    print(f'Passed public factory process acceptance for {opts.case}')

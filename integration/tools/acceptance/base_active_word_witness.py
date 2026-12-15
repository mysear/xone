#!/usr/bin/env python3
"""Compare all three active Slipstream bitmap words with two pinned RPC sources."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

from base_active_follow import PROOF, RPC, RPC_SHA
from base_active_quoter import DEFAULT_RPC, checks
from base_active_word_state import verify_state
from current_v2_evidence import canonical, provider_id, require, sha
from launch_parser_windows import hex_digest, read_object
from parser_pool_witness import MAX_WITNESS_BUNDLE_BYTES, WitnessRPC
from slipstream_history_window import block_ref, validate_sources
from slipstream_history_witness import _request, _result


def _source(endpoint, views, retained):
    rpc = WitnessRPC(endpoint, 48, retained)

    def exchange(request):
        rpc.exchange(endpoint, request, request['method'])
        records = rpc.records if retained is None else retained
        return records[rpc.offset - 1]

    counts = []
    for view in views:
        block = view['reference']['block']
        request = _request('eth_getBlockByNumber', [hex(block['number_or_slot']), False])
        header = _result(exchange(request), request)
        require(block_ref(header) == block, 'WORD_WITNESS_HEADER')
        counts.append(verify_state(endpoint, block, view['pools'][0], exchange))
    require(retained is None or rpc.offset == len(retained), 'WORD_WITNESS_EXTRA')
    return dict(source_id=provider_id(endpoint), tick_counts=counts,
                records=rpc.records if retained is None else retained)


def compare(report, report_sha256, archive=None):
    validate_sources(RPC, RPC, PROOF, DEFAULT_RPC)
    require(report['passed'] is True and report['case'] == 'base-active-static-cross-words'
            and report['rpc_sha256'] == RPC_SHA and hex_digest(report['word_archive_sha256']),
            'WORD_WITNESS_REPORT')
    # Reuse the four-view pool, height, restart and quote bindings before contacting either source.
    require(len(list(checks(report))) == 4 * (16 + 2), 'WORD_WITNESS_QUOTES')
    views = report['views']
    require(canonical(views[2]['pools']) == canonical(views[3]['pools']), 'WORD_WITNESS_RESTART')
    meta = dict(version=1, report_sha256=report_sha256, word_archive_sha256=report['word_archive_sha256'])
    retained = [None, None]
    if archive is not None:
        require(isinstance(archive, dict) and set(archive) == {*meta, 'sources'}
                and all(archive[k] == v for k, v in meta.items())
                and isinstance(archive['sources'], list) and len(archive['sources']) == 2,
                'WORD_WITNESS_BINDING')
        for i, item in enumerate(archive['sources']):
            require(isinstance(item, dict) and item.get('source_id') == provider_id(DEFAULT_RPC[i])
                    and isinstance(item.get('records'), list), 'WORD_WITNESS_SOURCE')
            retained[i] = item['records']
    with ThreadPoolExecutor(max_workers=2) as executor:
        sources = list(executor.map(_source, DEFAULT_RPC, [views[:3]] * 2, retained))
    result = dict(meta, sources=sources)
    require(archive is None or canonical(archive) == canonical(result), 'WORD_WITNESS_CONTENT')
    return result


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument('--report', type=Path, required=True)
    mode = cli.add_mutually_exclusive_group(required=True)
    mode.add_argument('--output', type=Path)
    mode.add_argument('--replay', type=Path)
    cli.add_argument('--expected-sha256')
    args = cli.parse_args()
    if (args.expected_sha256 is not None) != bool(args.replay):
        cli.error('--expected-sha256 is required only with --replay')
    if args.output and args.output.exists():
        cli.error('--output must be a new file')
    report, report_hash = read_object(args.report, MAX_WITNESS_BUNDLE_BYTES)
    archive = None
    if args.replay:
        archive, digest = read_object(args.replay, MAX_WITNESS_BUNDLE_BYTES)
        require(digest == args.expected_sha256, 'WORD_WITNESS_DIGEST')
    result = compare(report, report_hash, archive)
    if args.output:
        raw = canonical(result).encode()
        require(len(raw) <= MAX_WITNESS_BUNDLE_BYTES, 'WORD_WITNESS_SIZE')
        with args.output.open('xb') as stream:
            stream.write(raw)
        digest = sha(raw)
    print(digest, 'calls', sum(len(s['records']) for s in result['sources']),
          'ticks per source', result['sources'][0]['tick_counts'])


if __name__ == '__main__':
    main()

#!/usr/bin/env python3
"""Measure HEAD_FIRST recovery across three controlled Solana slot gaps."""
import argparse
import base64
from collections import Counter
from contextlib import contextmanager, nullcontext
import hashlib
import json
from pathlib import Path
import secrets
import subprocess
import tempfile
import time

from configuration import save_config
from infrastructure import Infrastructure
from r01_r04_recovery_process import expire_owner_cursor, owner_cursor
from r01_public_catalog_solana_bank import CLOCK, account_bytes
from r01_public_catalog_solana_process import (
    CHAIN, ROOT, FixedBankRPC, archived_live_bank_inputs,
    capacity_binary, free_port, live_quote_requests, live_scope_quotes, make_configs,
    read_http, router_scope_ready,
)
from r01_public_catalog_solana_rebuild import VerificationError, b58encode, require
from r04_verified_recovery_process import stop


OUTAGE_SECONDS = (3600, 86400, 2592000)
SLOT_DURATION_MS = 400
CURRENT_STATE_MAX_AGE_MS = 120000
STARTUP_TIMEOUT_SECONDS = 20
TOPIC = 'canonical.solana-mainnet.v1'


class RecoveryBankRPC(FixedBankRPC):
    previous_anchor = None

    def advance(self, slots):
        self.previous_anchor = (self.slot, self.block)
        self.slot += slots
        timestamp = int(time.time())
        parent = self.slot - 1

        def blockhash(slot):
            return b58encode(hashlib.sha256(f'controlled-recovery:{slot}'.encode()).digest())

        self.block = {
            'blockhash': blockhash(self.slot), 'parentSlot': parent,
            'previousBlockhash': blockhash(parent), 'blockTime': timestamp,
        }
        clock = bytearray(account_bytes(self.accounts[CLOCK]))
        clock[0:8] = self.slot.to_bytes(8, 'little')
        clock[32:40] = timestamp.to_bytes(8, 'little', signed=True)
        self.accounts[CLOCK]['data'][0] = base64.b64encode(clock).decode()

    def dispatch(self, method, params):
        if self.previous_anchor and method == 'getBlock' and params[0] == self.previous_anchor[0]:
            require(params[1]['commitment'] == 'finalized' and params[1]['transactionDetails'] == 'none',
                    'recovery-ancestor-header-only')
            return self.previous_anchor[1]
        return super().dispatch(method, params)


@contextmanager
def running(binary, directory, config):
    path = save_config(directory, config)
    log_path = directory / 'process.log'
    with log_path.open('w') as log:
        process = subprocess.Popen([binary, '--config', str(path)], stdout=log, stderr=subprocess.STDOUT)
        try:
            yield process
        except VerificationError as error:
            if process.poll() not in (None, 0):
                with log_path.open('rb') as output:
                    output.seek(max(0, log_path.stat().st_size - 1200))
                    tail = output.read(1200).decode(errors='replace').strip()
                tail = tail.replace(config['api']['auth_token'], '[redacted]')
                raise VerificationError(f'{directory.name}:{error}:{tail}') from error
            raise
        finally:
            stop(process)


def await_http(process, probe, ready, deadline, label):
    last_status = None
    while time.monotonic() < deadline:
        require(process.poll() is None, f'{label}:process-exited:{process.returncode}')
        response = probe()
        last_status = response['http_status']
        if ready(response) and time.monotonic() <= deadline:
            return response['body']
        time.sleep(0.02)
    require(False, f'{label}:timeout:last-http-status:{last_status}')


def configure_kafka(parser, router, infra):
    for config in (parser, router):
        config['journal'].update(transport='kafka', poll_interval_ms=200)
        config['journal']['kafka'].update(
            brokers=[infra.broker], topics={CHAIN: TOPIC}, transaction_timeout_ms=4000,
        )
    parser['control'].update(
        backend='postgres', dsn_file=str(infra.dsnfile),
        lease_ttl_ms=30000, renewal_ms=1000, min_commit_remaining_ms=7000,
    )


def recover_case(directory, parser_bin, router_bin, fixture, outage_seconds, *, browser_check=False, infra=None):
    old_slot = fixture.slot
    gap_slots = outage_seconds * 1000 // SLOT_DURATION_MS
    server = fixture.serve()
    try:
        token = secrets.token_urlsafe(32)
        parser_port, router_port = free_port(), free_port()
        parser_url, router_url = (f'http://127.0.0.1:{port}' for port in (parser_port, router_port))
        configs = make_configs(
            fixture, directory, f'http://127.0.0.1:{server.server_port}', parser_port, router_port, token,
        )
        parser, router = configs['parser'], configs['router']
        if infra is not None:
            configure_kafka(parser, router, infra)
        parser['history'].update(enabled=True, max_worker_share=0.0)
        pools = parser['chains'][0]['pools']
        pool = pools[0]
        quote_path, quote = live_quote_requests(pool['token0'], pool['token1'], 1)[0]
        baseline_url = f'{parser_url}/internal/chains/{CHAIN}/baseline'
        scope_url = f'{router_url}/internal/chains/{CHAIN}/status'
        retention = None

        def baseline(process, deadline, *, advancing=False):
            def ready(response):
                return response['http_status'] == 200 and (
                    not advancing
                    or response['body']['reference']['block']['number_or_slot'] == fixture.slot
                )

            snapshot = await_http(process, lambda: read_http(baseline_url, token),
                                  ready, deadline, 'parser-baseline')
            check = snapshot['reference']['block']
            require(check['number_or_slot'] == fixture.slot and check['hash'] == fixture.block['blockhash'],
                    'parser-baseline-anchor')
            require([row['pool_id'] for row in snapshot['pools']] == [pool['id']], 'parser-target-scope')
            return snapshot

        def await_scope(process, ref, deadline):
            return await_http(process, lambda: read_http(scope_url, token),
                              lambda response: router_scope_ready(response, ref), deadline, 'router-scope')

        with running(parser_bin, directory / 'initial-parser', parser) as owner:
            initial = baseline(owner, time.monotonic() + STARTUP_TIMEOUT_SECONDS)
            with running(router_bin, directory / 'initial-router', router) as replica:
                await_scope(replica, initial['reference'], time.monotonic() + STARTUP_TIMEOUT_SECONDS)
                initial_quotes = live_scope_quotes(
                    router_url, token, initial['reference'], pools, expected_history_gaps=initial['history_gaps'],
                )
            if infra is not None:
                old_cursor = owner_cursor(parser_url, token, chain=CHAIN, topic=TOPIC)

        if infra is not None:
            low_before, low = expire_owner_cursor(infra, directory, old_cursor, topic=TOPIC)
            retention = {'expired_owner_cursor': old_cursor, 'low_watermark_before': low_before,
                         'low_watermark_after': low}

        recovery_trace_start = len(fixture.trace)
        fixture.advance(gap_slots)
        require(initial['reference']['block']['timestamp_ms'] + CURRENT_STATE_MAX_AGE_MS
                < fixture.block['blockTime'] * 1000, 'recovery-previous-anchor-must-be-stale')
        parser['startup']['max_baseline_age_ms'] = CURRENT_STATE_MAX_AGE_MS
        router['routing']['max_state_age_ms'] = CURRENT_STATE_MAX_AGE_MS
        router['state']['path'] = str(directory / 'cold-router-state')
        with running(router_bin, directory / 'cold-router', router) as replica:
            await_http(replica, lambda: read_http(router_url + '/health/live', token),
                       lambda response: response['http_status'] == 200,
                       time.monotonic() + STARTUP_TIMEOUT_SECONDS, 'router-live')
            refusals = 0
            for sell, buy in ((pool['token0'], pool['token1']), (pool['token1'], pool['token0'])):
                for path, request in live_quote_requests(sell, buy, 1):
                    unavailable = read_http(router_url + path, token, request)
                    require(unavailable['http_status'] == 503 and unavailable['body']['error'] == 'CHAIN_NOT_READY',
                            f'cold-quote-without-owner:{request["kind"]}:{sell}:{unavailable["http_status"]}')
                    refusals += 1
            started = time.monotonic()
            deadline = started + STARTUP_TIMEOUT_SECONDS
            with running(parser_bin, directory / 'recovered-parser', parser) as owner:
                recovered = baseline(owner, deadline)
                baseline_ms = round((time.monotonic() - started) * 1000, 3)
                ref = recovered['reference']
                await_scope(replica, ref, deadline)
                scope_ms = round((time.monotonic() - started) * 1000, 3)
                first = await_http(replica, lambda: read_http(router_url + quote_path, token, quote),
                                   lambda response: response['http_status'] == 200, deadline, 'router-fast-quote')
                quote_ms = round((time.monotonic() - started) * 1000, 3)
                require(first['snapshotRef'] == ref and first['grossBuyAmount'] == initial_quotes[0]['exact_in_output'],
                        'recovered-first-quote-value-or-anchor')
                gap = {'from': old_slot + 1, 'to': fixture.slot - 1, 'reason': 'HEAD_FIRST_HISTORY_DECOUPLED'}
                require(gap in recovered['history_gaps'],
                        f'recovered-baseline-gap:{gap}:{recovered["history_gaps"]}')
                require(first['quality'].get('historyIndependent') is True
                        and first['quality'].get('historyGaps') == recovered['history_gaps'],
                        'recovered-first-quote-history-gaps')
                quotes = live_scope_quotes(
                    router_url, token, ref, pools, expected_history_gaps=recovered['history_gaps'],
                )
                require(quotes == initial_quotes, 'recovered-quote-values')
                history = read_http(f'{parser_url}/internal/chains/{CHAIN}/history-status', token)
                require(history['http_status'] == 200, 'recovered-history-status')
                queue = history['body']['queue']
                require(queue['enabled'] and queue['history_independent']
                        and history['body']['max_worker_share'] == 0.0 and queue['records'] == 0,
                        'history-disabled-work-during-recovery')
                jobs = queue['jobs']
                require(len(jobs) == 1, 'recovery-gap-job-count')
                job = jobs[0]
                require(job['from'] <= gap['from'] and job['to'] >= gap['to']
                        and job['next'] is not None and job['next'] <= gap['from'], 'recovered-unworked-gap')
                require(ref['online_generation'] > initial['reference']['online_generation']
                        and ref['writer_epoch'] > initial['reference']['writer_epoch']
                        and ref['canonical_epoch'] == initial['reference']['canonical_epoch'], 'recovered-generation-fence')
                if retention is not None:
                    fresh_cursor = owner_cursor(parser_url, token, chain=CHAIN, topic=TOPIC)
                    require(fresh_cursor > retention['low_watermark_after'], 'recovered-kafka-cursor')
                    retention['recovered_owner_cursor'] = fresh_cursor
                if browser_check:
                    browser_input = dict(router=router_url, token=token, chain=CHAIN,
                                         pools={pool['id']: pool['protocol']}, markets=quotes, snapshot=ref,
                                         hops=1, historyGaps=recovered['history_gaps'])
                    subprocess.run(
                        ['node', str(ROOT / 'frontend/test/solana-live-quotes-browser.mjs')],
                        input=json.dumps(browser_input), text=True, check=True, timeout=90,
                    )
                recovery_trace_end = len(fixture.trace)
                recovery_slot = fixture.slot
                fixture.advance(1)
                deadline = time.monotonic() + STARTUP_TIMEOUT_SECONDS
                continued = baseline(owner, deadline, advancing=True)
                continued_ref = continued['reference']
                require(continued_ref['online_generation'] > ref['online_generation']
                        and continued_ref['journal_seq'] > ref['journal_seq']
                        and continued_ref['writer_epoch'] == ref['writer_epoch']
                        and continued_ref['canonical_epoch'] == ref['canonical_epoch'], 'continued-generation-fence')
                require(continued['history_gaps'] == recovered['history_gaps'], 'continued-baseline-history-gaps')
                await_scope(replica, continued_ref, deadline)
                continued_quotes = live_scope_quotes(
                    router_url, token, continued_ref, pools, expected_history_gaps=continued['history_gaps'],
                )
                require(continued_quotes == quotes, 'continued-quote-values')

        trace = fixture.trace[recovery_trace_start:recovery_trace_end]
        methods = Counter(row['request']['method'] for row in trace)
        require(not (methods.keys() & {'getBlocks', 'getBlocksWithLimit', 'getFirstAvailableBlock'}),
                'head-first-issued-history-reads')
        require(not any(row['error'] for row in trace), 'recovery-unserved-rpc-request')
        block_requests = [row['request']['params'] for row in trace if row['request']['method'] == 'getBlock']
        require(all(params[0] in (old_slot, recovery_slot) and params[1]['transactionDetails'] == 'none'
                    for params in block_requests), 'recovery-block-header-only')
        ancestor_headers = sum(params[0] == old_slot for params in block_requests)
        require(ancestor_headers == 1, 'recovery-ancestor-header-count')
        return {
            'equivalent_offline_seconds': outage_seconds, 'slot_advance': gap_slots,
            'initial_snapshot': initial['reference'], 'recovered_snapshot': ref, 'history_gap': gap,
            'quote_history_gaps': first['quality']['historyGaps'],
            'next_snapshot': continued_ref, 'next_quote_history_gaps': continued['history_gaps'],
            'history_records': queue['records'], 'history_jobs': len(queue['jobs']),
            'cold_quote_without_owner_http_status': unavailable['http_status'],
            'cold_quote_refusals': refusals,
            'first_qualified_baseline_ms': baseline_ms, 'first_qualified_scope_ms': scope_ms,
            'first_fast_quote_ms': quote_ms, 'quotes': quotes, 'recovery_rpc_methods': dict(methods),
            'previous_anchor_header_reads': ancestor_headers,
            'kafka_retention': retention,
        }
    finally:
        server.shutdown()
        server.server_close()


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument('--parser-bin', required=True, type=Path)
    cli.add_argument('--router-bin', required=True, type=Path)
    cli.add_argument('--browser', action='store_true', help='verify gap display with the frontend on 127.0.0.1:5173')
    cli.add_argument('--kafka-retention', action='store_true',
                     help='recover from a new owner baseline after deleting the old Kafka cursor')
    args = cli.parse_args()
    parser_bin, router_bin = (str(path.resolve(strict=True)) for path in (args.parser_bin, args.router_bin))
    binaries = {name: capacity_binary(path) for name, path in (('parser', Path(parser_bin)), ('router', Path(router_bin)))}
    with tempfile.TemporaryDirectory(prefix='xone-solana-recovery-') as tmp, archived_live_bank_inputs() as inputs:
        cases = []
        for outage in OUTAGE_SECONDS:
            fixture = RecoveryBankRPC('cpmm', **inputs)
            with Infrastructure(topics=(TOPIC,)) if args.kafka_retention else nullcontext() as infra:
                cases.append(recover_case(
                    Path(tmp) / str(outage), parser_bin, router_bin, fixture, outage,
                    browser_check=args.browser, infra=infra,
                ))
    require(binaries == {name: capacity_binary(path) for name, path in (
        ('parser', Path(parser_bin)), ('router', Path(router_bin)),
    )}, 'recovery-binary-changed')
    print(json.dumps({
        'passed': True, 'gap_model': 'controlled_slot_advance', 'slot_duration_ms': SLOT_DURATION_MS,
        'measured_wallclock_outage': False,
        'transport': 'kafka' if args.kafka_retention else 'http-development',
        'quote_verification': 'FAST', 'browser_quotes_verified': args.browser, 'binaries': binaries, 'cases': cases,
    }, indent=2))


if __name__ == '__main__':
    main()

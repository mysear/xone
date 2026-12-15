#!/usr/bin/env python3
"""Reject the real BSC factory account with unrelated slots at the pinned V2 block."""
import argparse
from contextlib import ExitStack
import json
from pathlib import Path
import secrets
import tempfile
import time

from grid_factory_proofs import MISSING, generate_fields
from grid_parser_process import GridReplay, original_reports, restore_pancake_capture
from grid_parser_rpc import GridRPC
from r01_public_catalog import ROOT, require, sha256
from r01_public_catalog_evm_normal import StageFixedRPC, validate_cache
from r01_public_catalog_evm_process import captured_calls, read_http
from shared_evm_replay import grid_check, inputs, rejected_quotes, service


CASE = 'bsc-pancake-v2'
CHAIN = 'evm:56'
CONTROL = 'evm:1'
PROOF_SHA = '12d018e6d3de5f160cfa2f877781b1ee11659e47c602ea4e0c30eec55549b3b1'
ERROR = 'STATE_STORAGE_REQUEST_COVERAGE'


class WrongSlotsRPC(StageFixedRPC):
    """Fault injection only. Never expose this response through the positive GridRPC."""

    def __init__(self, capture, directory, probe, field):
        source = ROOT / capture['catalog_row']['directory']
        super().__init__(source, captured_calls(capture), capture['public_batches'], directory,
                         probe.get('storage_reads', []))
        GridRPC._bsc_receipts(self, source)
        require(self.height == 136159243 and self.header['hash'] == field['block_hash']
                and self.header['stateRoot'] == field['state_root'] and field['missing'] == MISSING,
                'BSC_NEGATIVE_ARCHIVE')
        raw = (source / 'rpc/0109-eth_getProof.json').read_bytes()
        require(sha256(raw) == PROOF_SHA, 'BSC_NEGATIVE_PROOF_PIN')
        wire = json.loads(raw)
        self.expected = field['factory_request']['params']
        address, keys, anchor = self.expected
        self.proof = wire['response']['result']
        self.check_anchor(anchor)
        require(wire['method'] == 'eth_getProof' and wire['params'][0] == self.proof['address'].lower() == address
                and wire['params'][2] == hex(self.height) and len(set(keys)) == 2
                and set(keys).isdisjoint(row['key'] for row in self.proof['storageProof']),
                'BSC_NEGATIVE_SLOT_SOURCE')

    def dispatch(self, method, params):
        if method == 'eth_getProof':
            require(params == self.expected, 'BSC_NEGATIVE_UNEXPECTED_PROOF')
            return self.proof
        return super().dispatch(method, params)


def proof_observations(fixture):
    trace = fixture.trace.copy()
    require(all(row['error'] is None for row in trace), 'BSC_NEGATIVE_RPC_ERROR')
    calls = [row for row in trace if row['method'] == 'eth_getProof']
    digest = sha256(json.dumps(fixture.proof, sort_keys=True).encode())
    require(calls and all(row['params'] == fixture.expected and row['result_sha256'] == digest for row in calls),
            'BSC_NEGATIVE_NO_MATCHING_PROOF')
    return dict(count=len(calls), params=fixture.expected, result_sha256=digest, archive_sha256=PROOF_SHA)


def quote_case(original):
    forward = original['quote_request']
    reverse = dict(forward, sellToken=forward['buyToken'], buyToken=forward['sellToken'],
                   sellAmount=str(original['original_VM_recipient_delta']))
    rows = []
    for request, other in ((forward, reverse), (reverse, forward)):
        out = dict(request, kind='EXACT_OUT', buyAmount=other['sellAmount'],
                   maxSellAmount=str(2**256 - 1), slippageBps=0)
        del out['sellAmount']
        rows.extend([(request, None), (out, None)])
    return dict(baseline=original['parser_baseline']['body'], rows=rows)


def rejection(log, processes):
    deadline = time.monotonic() + 45
    while time.monotonic() < deadline:
        require(all(proc.poll() is None for proc in processes), 'BSC_NEGATIVE_PROCESS_EXIT')
        pos = log.tell()
        line = log.readline()
        if not line.endswith('\n'):
            log.seek(pos)
            time.sleep(.1)
            continue
        event = json.loads(line)
        fields = event.get('fields', {})
        if event.get('event') in ('chain_start_failed', 'chain_sync_failed') and fields.get('chain_key') == CHAIN:
            require(fields.get('error_code') == ERROR, 'BSC_NEGATIVE_WRONG_FAILURE')
            if event['event'] == 'chain_sync_failed':
                return dict(event=event['event'], chain_key=CHAIN, error_code=ERROR)
    raise RuntimeError('BSC_NEGATIVE_MISSING_FAILURE')


def unavailable(parser, router, token):
    result = {}
    for name, url, endpoint in [('parser', parser, 'baseline'), ('router', router, 'status')]:
        reply = read_http(f'{url}/internal/chains/{CHAIN}/{endpoint}', token)
        require(reply['status'] == 503 and reply['body']['error'] == 'CHAIN_NOT_READY',
                'BSC_NEGATIVE_UNEXPECTED_READINESS:' + name)
        result[name] = dict(status=503, error='CHAIN_NOT_READY')
    return result


def control_quotes(case, parser, router, token, *, startup):
    path = '/internal/chains/' + CONTROL
    deadline = time.monotonic() + 45
    while True:
        baseline = read_http(parser + path + '/baseline', token)
        status = read_http(router + path + '/status', token)
        if baseline['status'] == status['status'] == 200 and status['body']['ready']:
            break
        require(startup and time.monotonic() < deadline, 'BSC_NEGATIVE_CONTROL_UNAVAILABLE')
        time.sleep(.25)
    state = status['body']
    require(state['chain_key'] == CONTROL and state['scope_pool_count'] == 1
            and state['snapshot_ref'] == baseline['body']['reference'], 'BSC_NEGATIVE_CONTROL_REFERENCE')
    return dict(reference=state['snapshot_ref'], view=state['quote_view_id'],
                rows=grid_check(case, baseline['body'], state, router, token))


def local_chain(stack, key, fixture, pool):
    server = fixture.serve()
    stack.callback(server.server_close)
    stack.callback(server.shutdown)
    return dict(key=key, owner_service='chain-parser-go', assignment_version=1,
                genesis_hash=fixture.genesis['hash'], rpc_urls=[f'http://127.0.0.1:{server.server_port}'],
                pools=[pool], confirmation_tag='finalized', auto_reorg_window=128)


def replay(args):
    original, report_sha = original_reports(args.reports)[CASE]
    directory = (ROOT / original['capture']['path']).parent
    checked = args.out / 'getter-recheck.json'
    capture = restore_pancake_capture(original, checked, args.out / 'getter-recheck.log')
    probe = json.loads(checked.read_bytes())
    validate_cache(capture, probe)
    fields_path = args.out / 'parser-fields.json'
    fields = generate_fields(args.reports, fields_path)
    field, = [r for r in fields['rows'] if r['archive_id'] == CASE]
    require(field['report_sha256'] == report_sha, 'BSC_NEGATIVE_REPORT_CHANGED')
    fixture = WrongSlotsRPC(capture, directory, probe, field)
    row = capture['catalog_row']
    require(row['genesis_hash'] == fixture.genesis['hash'] and row['chain_id'] == 56, 'BSC_NEGATIVE_CHAIN')
    report = dict(id=row['id'], fixed_H=row['anchor'], capture=original['capture'],
                  original_VM_reference=original['original_VM_reference'], state_root=field['state_root'])
    # If every chain fails at startup the owner exits by design. A pinned healthy
    # chain keeps both real services running and rules out a global outage.
    controls, report['control_inputs'] = inputs(args.reports)
    control = controls[CONTROL]
    token = secrets.token_urlsafe(32)
    with ExitStack() as stack:
        chain = local_chain(stack, CHAIN, fixture, capture['pool_config'])
        healthy = local_chain(stack, CONTROL, control['source'], control['pool'])
        strict = chain.copy()
        GridReplay(original, field, sha256(fields_path.read_bytes())).configure(strict, report)
        root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix='xone-bsc-rejection-')))
        parser, owner = stack.enter_context(service(args.go_parser, 'chain-parser-go', [strict, healthy],
                                                   root, args.out, token))
        router, consumer = stack.enter_context(service(args.router, 'dex-router', [chain, healthy],
                                                      root, args.out, token, parser))
        report.update(parser_pid=owner.pid, router_pid=consumer.pid)
        with (args.out / 'chain-parser-go.log').open() as log:
            report['failure'] = rejection(log, [owner, consumer])
        report['proof'] = proof_observations(fixture)
        report['control_before'] = control_quotes(control, parser, router, token, startup=True)
        report['before'] = unavailable(parser, router, token)
        report['quotes'] = rejected_quotes(quote_case(original), router, token)
        report['control_after'] = control_quotes(control, parser, router, token, startup=False)
        report['after'] = unavailable(parser, router, token)
    proof_observations(fixture)
    require(all(row['error'] is None for row in control['source'].trace), 'BSC_NEGATIVE_CONTROL_RPC_ERROR')
    return report


def main():
    cli = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    for name in ('reports', 'go-parser', 'router', 'out'):
        cli.add_argument('--' + name, type=Path, required=True)
    args = cli.parse_args()
    args.out = args.out.resolve()
    args.out.mkdir(mode=0o700, parents=True, exist_ok=False)
    args.go_parser = args.go_parser.resolve(strict=True)
    args.router = args.router.resolve(strict=True)
    args.reports = args.reports.resolve(strict=True)
    binaries = dict(parser=args.go_parser, router=args.router)
    pins = {name: sha256(path.read_bytes()) for name, path in binaries.items()}
    result = replay(args)
    require(all(sha256(path.read_bytes()) == pins[name] for name, path in binaries.items()), 'BINARY_CHANGED')
    result.update(negative_test_passed=True, strict_coverage_added=0, production_ready=False,
                  authority='Fixed historical wrong-slot rejection only', binaries=pins,
                  tool_sha256=sha256(Path(__file__).read_bytes()))
    (args.out / 'report.json').write_text(json.dumps(result, indent=2) + '\n')


if __name__ == '__main__':
    main()

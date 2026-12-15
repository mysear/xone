#!/usr/bin/env python3
"""Run normal Rust owner and independent router in separate current test binaries."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import signal
import subprocess
import time
ROOT=Path(__file__).resolve().parents[3]
TOPIC = 'test.rust-owner-recovery'
OWNER = 'service::checkpoint::recovery_tests::actual_rust_owner_serves_uploaded_checkpoint_and_two_real_kafka_baselines_to_external_router'
ROUTER = 'remote_checkpoint::live_rust_owner_tests::actual_rust_owner_remote_checkpoint_replays_into_independent_router_and_quotes_attested_head'

def stop(child):
    if child.poll() is None:
        os.killpg(child.pid,signal.SIGTERM)
        try:child.wait(timeout=3)
        except subprocess.TimeoutExpired:os.killpg(child.pid,signal.SIGKILL);child.wait()

def run_live(out,broker,environment,*,owner_binary=None,router_binary=None):
    if (owner_binary is None) != (router_binary is None):
        raise ValueError('Both test executables are required')
    directory=out/'actual-live-recovery';directory.mkdir(exist_ok=False)
    env=dict(environment,XONE_TEST_KAFKA_BROKER=broker,XONE_RUST_LIVE_RECOVERY_DIRECTORY=str(directory))
    owner_env=dict(env,CARGO_TARGET_DIR=str(ROOT/'integration/.runtime/design-review-parser-target'))
    router_env=dict(env,CARGO_TARGET_DIR=str(ROOT/'integration/.runtime/design-review-target'))
    owner_args=['cargo','+1.90.0','test','--locked','--manifest-path','chain-parser-rust/Cargo.toml','-p','xone-solana-ingest','--lib','actual_rust_owner_serves_uploaded_checkpoint_and_two_real_kafka_baselines','--','--include-ignored']
    router_args=['cargo','+1.90.0','test','--locked','--manifest-path','dex-router/Cargo.toml','-p','xone-quote-api','--lib','actual_rust_owner_remote_checkpoint_replays_into_independent_router','--','--include-ignored']
    owner_cwd = router_cwd = ROOT
    if owner_binary is not None:
        owner_args = [owner_binary, '--include-ignored', '--exact', OWNER]
        router_args = [router_binary, '--include-ignored', '--exact', ROUTER]
        owner_cwd = ROOT / 'chain-parser-rust/crates/solana-ingest'
        router_cwd = ROOT / 'dex-router/crates/quote-api'
    with (out/'live-rust-owner.log').open('wb') as owner_log,(out/'live-independent-router.log').open('wb') as router_log:
        owner=subprocess.Popen(owner_args,cwd=owner_cwd,env=owner_env,stdout=owner_log,stderr=subprocess.STDOUT,start_new_session=True)
        router=None
        try:
            deadline=time.monotonic()+60
            while not (directory/'ready.json').is_file():
                if owner.poll() is not None:raise RuntimeError('Live Rust owner exited before readiness; see '+str(out/'live-rust-owner.log'))
                if time.monotonic()>deadline:raise RuntimeError('Live Rust owner ready deadline exceeded')
                time.sleep(.05)
            router=subprocess.Popen(router_args,cwd=router_cwd,env=router_env,stdout=router_log,stderr=subprocess.STDOUT,start_new_session=True)
            try:code=router.wait(timeout=50)
            finally:(directory/'release').write_text('router execution finished\n')
            if code:raise RuntimeError('Independent router recovery failed; see '+str(out/'live-independent-router.log'))
            if owner.wait(timeout=10):raise RuntimeError('Live Rust owner completion failed')
        finally:
            (directory/'release').write_text('cleanup\n')
            if router is not None:stop(router)
            stop(owner)
    results=[]
    for name,required in [('live-rust-owner', OWNER), ('live-independent-router', ROUTER)]:
        raw=(out/(name+'.log')).read_bytes();text=raw.decode(errors='replace')
        summaries = [line for line in text.splitlines() if line.startswith('test result:')]
        if (b'\0' in raw or text.splitlines().count('test '+required+' ... ok') != 1
                or len(summaries) != 1 or not summaries[0].startswith('test result: ok. 1 passed; 0 failed; 0 ignored;')):
            raise RuntimeError('Expected one successful live test: '+name)
        results.append((name,raw,1))
    if not (directory/'independent-router.json').is_file():raise RuntimeError('Missing independent router actual HTTP proof')
    return results


def verify_recovery(directory, broker):
    ready = json.loads((directory / 'ready.json').read_bytes())
    proof = json.loads((directory / 'independent-router.json').read_bytes())
    old, head = ready['checkpoint_reference'], ready['target_reference']
    start, end = ready['checkpoint_cursor'], ready['target_cursor']
    if not (ready['broker'] == broker and ready['topic'] == start['topic'] == end['topic'] == TOPIC
            and start['partition'] == end['partition'] == 0 and 0 <= start['offset'] < end['offset']
            and old['block']['chain_key'] == head['block']['chain_key'] == ready['chain_key']
            and old['block']['number_or_slot'] + 2 == head['block']['number_or_slot']
            and old['journal_seq'] + 2 == head['journal_seq']
            and old['online_generation'] + 2 == head['online_generation']
            and all(proof[k] == ready[k] for k in ('checkpoint_reference', 'target_reference', 'target_cursor'))):
        raise RuntimeError('Checkpoint and two committed updates do not match the Router head')

    quotes = proof['quotes']
    if len(quotes) != 4 or proof['quote'] != quotes[0]:
        raise RuntimeError('Missing bidirectional recovery quotes')
    amounts = {}
    pools = set()
    for q in quotes:
        route, = q['routes']
        path = route['path'] if q['kind'] == 'EXACT_IN' else route
        edge, = path['edges']
        if not (q['snapshotRef'] == head and q['chainKey'] == ready['chain_key']
                and q['verification']['level'] == 'INDICATIVE' and q['verification']['success'] is False
                and edge['protocol'] == 'raydium-cpmm-creator' and type(edge['zero_for_one']) is bool
                and route['amount_in'] == path['amount_in'] == q['consumedIn']
                and route['amount_out'] == path['amount_out'] == q['grossBuyAmount']):
            raise RuntimeError('Recovered quote is detached from the committed pool or head')
        pools.add(edge['pool_id'])
        amounts[(q['kind'], edge['zero_for_one'])] = (q['consumedIn'], q['grossBuyAmount'])
    # The final owner update changes raw vault 0 to 10,201. The four amounts
    # distinguish it from both the staged checkpoint and the intermediate view.
    if len(pools) != 1 or amounts != {
            ('EXACT_IN', True): ('2236', '3589'), ('EXACT_OUT', True): ('1288', '2236'),
            ('EXACT_IN', False): ('2236', '1020'), ('EXACT_OUT', False): ('5656', '2236')}:
        raise RuntimeError('Wrong amounts or directions for the final recovered pool')
    return dict(checkpoint_offset=start['offset'], target_offset=end['offset'],
                target_journal_seq=head['journal_seq'], quotes=len(quotes))


def sha(path):
    with path.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def main():
    from infrastructure import Infrastructure
    from weighted_evidence import write_result

    parser = argparse.ArgumentParser(description=__doc__)
    for flag in ('--output', '--owner-binary', '--router-binary'):
        parser.add_argument(flag, type=Path, required=True)
    args = parser.parse_args()
    binaries = {key: getattr(args, key).resolve(strict=True) for key in ('owner_binary', 'router_binary')}
    out = args.output.resolve()
    out.mkdir(mode=0o700, parents=True, exist_ok=False)
    pins = {key: sha(path) for key, path in binaries.items()}
    report = dict(scope='CONTROLLED_SOLANA_SOURCE_LOCAL_KAFKA_INDEPENDENT_ROUTER',
                  passed=False, production_ready=False, mainnet_verified=False, independent_fault_domains=False,
                  binary_sha256=pins, runner_sha256=sha(Path(__file__)))
    write_result(out/'report.json', report)
    with Infrastructure(topics=[TOPIC]) as infra:
        run_live(out, infra.broker, os.environ, **binaries)
        report.update(verify_recovery(out/'actual-live-recovery', infra.broker))
    if any(sha(path) != pins[key] for key, path in binaries.items()):
        raise RuntimeError('Recovery executable changed during run')
    report['artifacts'] = {str(p.relative_to(out)): sha(p) for p in sorted(out.rglob('*'))
                           if p.is_file() and p != out/'report.json'}
    report['passed'] = True
    write_result(out/'report.json', report)
    print(json.dumps(report))


if __name__ == '__main__':
    main()

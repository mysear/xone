#!/usr/bin/env python3
"""Correlate concurrent funded HTTP quotes, publication logs and retained evidence."""
import argparse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from hashlib import sha256
import json
from pathlib import Path
import re
import secrets
import subprocess
import tempfile
import threading
import urllib.error
import urllib.request

from configuration import ROOT, config_for, sample_for, save_config, service_command
from smoke import http, port, wait, wait_scope

CHAIN = "evm:31337"
ROUTER = "dex-router"
GO = "chain-parser-go"
BURST = 8
V2 = ROOT / "dex-router/test/contracts/v2-exact-out.json"


def write_bank(fixtures):
    # Use a pinned, complete V2 bank. The generic A/B sample lacks numeric
    # token addresses, reserve balances and the swap state required by ExactOut.
    bank = json.loads(V2.read_bytes())
    header = bank["cases"][0]["source"]["header"]
    tokens = bank["grid"]["paths"][0]
    pool, = [p for p in bank["grid"]["pools"] if [p["token0"], p["token1"]] == tokens]
    sample_for(CHAIN, fixtures, header["timestamp"] * 1000)
    path = fixtures / "evm-31337.json"
    sample = json.loads(path.read_bytes())
    sample["pools"] = [pool]
    ref = sample["reference"]
    ref["block"].update(number_or_slot=header["number"], hash=header["hash"], parent_hash=header["parent_hash"])
    for key, field in (("scope_hash", "pool_id"), ("adapter_set_hash", "adapter_version")):
        ref[key] = sha256(json.dumps([pool[field]]).encode()).hexdigest()
    path.write_text(json.dumps(sample))


def require(condition, reason):
    if not condition:
        raise AssertionError(reason)


@contextmanager
def service(name, binary, root, token, out, source=None):
    directory = root / name
    cfg = config_for(name, directory, token, port())
    cfg["chains"] = [c for c in cfg["chains"] if c["key"] == CHAIN]
    fixtures = None
    if name == GO:
        fixtures = directory / "fixtures"
        write_bank(fixtures)
    else:
        cfg["journal"]["source_urls"] = [source]
        cfg["routing"].update(quote_ttl_ms=60000)
        cfg["logging"]["trace_sample_every"] = 1
    config = save_config(directory / "config", cfg)
    command = service_command(name, config, fixtures)
    command[0] = str(binary)
    base = "http://" + cfg["api"]["listen"]
    with (out / (name + ".log")).open("xb") as log:
        proc = subprocess.Popen(command, cwd=ROOT / name, stdout=log, stderr=subprocess.STDOUT)
        try:
            wait(base + "/health/ready")
            yield base
            require(proc.poll() is None, name + " exited during test")
        finally:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()


def exercise(router, token, snapshot, kind):
    reference = snapshot["reference"]
    pool, = snapshot["pools"]
    exact_in = kind == "EXACT_IN"
    url = router + ("/v1/quote" if exact_in else "/v1/quote-exact-out")
    payload = dict(chainKey=CHAIN, kind=kind, sellToken=pool["token0"], buyToken=pool["token1"],
                   caller="0x" + "11" * 20, recipient="0x" + "22" * 20,
                   slippageBps=50, verification="FAST", constraints={"maxHops": 1})
    payload.update(dict(sellAmount="1000") if exact_in else dict(buyAmount="1296", maxSellAmount="1100"))
    headers = {"Authorization": "Bearer " + token, "Content-Type": "application/json"}

    def send(body, gate=None):
        request = urllib.request.Request(url, data=json.dumps(body).encode(), headers=headers)
        if gate:
            gate.wait(timeout=10)
        try:
            with urllib.request.urlopen(request, timeout=5) as response:
                req_id = response.headers["x-request-id"]
                quote = json.load(response)
        except urllib.error.HTTPError as exc:
            try:
                reason = json.load(exc).get("error")
            except (ValueError, AttributeError):
                reason = None
            if not isinstance(reason, str) or not re.fullmatch(r"[A-Z][A-Z_0-9]{0,80}", reason):
                reason = "UNCLASSIFIED"
            raise AssertionError(f"{kind} HTTP {exc.code} {reason}") from None
        require(req_id and quote["kind"] == kind and quote["snapshotRef"] == reference,
                "Request or snapshot binding mismatch")
        require(quote["consumedIn"] == "1000" and quote["grossBuyAmount"] == "1296",
                "Unexpected V2 constant-product quote")
        require(quote["verification"]["level"] == "INDICATIVE", "Unexpected verification")
        return req_id, quote

    def evidence(q, body):
        code, record = http(router + "/internal/quotes/" + q["quoteId"] + "/evidence", token)
        require(code == 200 and record["snapshot_valid"] and not record["expired"], "Inactive quote")
        plan = record["execution_plan"]
        require(plan["snapshot"] == reference and plan["plan_hash"] == q["planHash"]
                and plan["context"]["caller"] == body["caller"]
                and plan["context"]["recipient"] == body["recipient"], "Plan identity mismatch")
        return record

    gate = threading.Barrier(BURST)
    with ThreadPoolExecutor(max_workers=BURST) as executor:
        burst = list(executor.map(lambda _: send(payload, gate), range(BURST)))
    retained = evidence(burst[0][1], payload)
    published = retained["quote"]
    require(any(q == published for _, q in burst), "No initial response matches retained evidence")
    other = dict(payload, caller="0x" + "33" * 20)
    isolated = send(other)
    require(evidence(isolated[1], other)["quote"] == isolated[1], "Second identity evidence changed")
    for field in ("quoteId", "requestHash", "planHash"):
        require(isolated[1][field] != published[field], "Caller collision in " + field)
    refreshed = send(payload)
    require(refreshed[1]["stateAgeMs"] > published["stateAgeMs"], "Age observation not refreshed")
    for _, q in burst + [refreshed]:
        require(q == dict(published, stateAgeMs=q["stateAgeMs"]), "Cache hit changed economic binding")
    require(evidence(published, payload) == retained, "Cache hit overwrote retained evidence")
    return burst + [isolated, refreshed]


def check_traces(log, responses):
    expected = dict(responses)
    require(len(expected) == len(responses), "Duplicate request ID")
    completed = Counter()
    traces = {}
    with log.open() as stream:
        for line in stream:
            if not line.startswith("{"):
                continue
            event = json.loads(line)
            if event.get("event") in ("quote_completed", "exact_out_quote_completed"):
                completed[event["fields"]["quote_id"]] += 1
            if event.get("event") != "quote_trace":
                continue
            fields = event["fields"]
            key = fields["request_id"]
            require(key not in traces and key in expected, "Unexpected trace request ID")
            q = expected[key]
            require(fields["http_status"] == 200 and fields["outcome"] == "success"
                    and fields["trace_id"] == key and fields["quote_id"] == q["quoteId"]
                    and fields["requestHash"] == q["requestHash"] and fields["kind"] == q["kind"]
                    and fields["quote_view_id"] == q["quoteViewId"] and fields["snapshot_ref"] == q["snapshotRef"]
                    and fields["graph_version"] == q["graphVersion"] and fields["engine_version"] == q["engineVersion"]
                    and event["config_release"] == q["configRelease"], "Trace binding mismatch for " + key)
            traces[key] = q["quoteId"]
    require(traces.keys() == expected.keys(), "Missing quote trace")
    require(len(completed) == 4 and completed == Counter(set(traces.values())), "Unexpected publication count")
    return traces


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for flag in ("--go-parser", "--router", "--out"):
        parser.add_argument(flag, type=Path, required=True)
    args = parser.parse_args()
    args.out.mkdir(mode=0o700, parents=True, exist_ok=False)
    binaries = {GO: args.go_parser.resolve(strict=True), ROUTER: args.router.resolve(strict=True)}
    digests = {name: sha256(path.read_bytes()).hexdigest() for name, path in binaries.items()}
    token = secrets.token_urlsafe(32)
    with tempfile.TemporaryDirectory(prefix="xone-burst-") as folder:
        root = Path(folder)
        with service(GO, binaries[GO], root, token, args.out) as go, \
                service(ROUTER, binaries[ROUTER], root, token, args.out, go) as router:
            wait_scope(router, token, CHAIN)
            code, snapshot = http(go + "/internal/chains/" + CHAIN + "/baseline", token)
            require(code == 200, "No owner baseline")
            responses = []
            for kind in ("EXACT_IN", "EXACT_OUT"):
                responses.extend(exercise(router, token, snapshot, kind))
    traces = check_traces(args.out / (ROUTER + ".log"), responses)
    for name, path in binaries.items():
        require(sha256(path.read_bytes()).hexdigest() == digests[name],
                name + " binary changed during acceptance")
    report = dict(passed=True, production_ready=False, burst_per_kind=BURST, binaries=digests,
                  request_to_quote=traces, snapshot=snapshot["reference"],
                  tool_sha256=sha256(Path(__file__).read_bytes()).hexdigest())
    (args.out / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    print(f"Verified {len(traces)} request traces and {len(set(traces.values()))} publications")


if __name__ == "__main__":
    main()

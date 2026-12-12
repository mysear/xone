"""Original native swap math on local Bank pools. No SBF, CPI or token transfers."""
from hashlib import sha256
import json
from pathlib import Path
import re
import subprocess


ROOT = Path(__file__).resolve().parents[3]
REFERENCE = ROOT / 'integration/tools/reference'
CPMM = 'raydium-cpmm-creator'
# Native harnesses consume the archived Pool JSON directly, including its local
# chain key and clock. Both concentrated-liquidity managers support ExactOut.
ENGINES = {
    CPMM: (
        ROOT / 'integration/.runtime/raydium-reference/target/debug/raydium-cpmm-reference',
        'raydium-cpmm', 'raydium_cpmm', 'raydium-cpmm/f4b9b263-spl-1'),
    'raydium-clmm-static': (
        Path('/tmp/xone-solana-advanced-ray/debug/solana-advanced-raydium-clmm-reference'),
        'solana-advanced/raydium-clmm', 'raydium_clmm', 'raydium-clmm/6d7a0f82-spl-static-1'),
    'orca-whirlpools-static': (
        REFERENCE / 'orca-whirlpools/target/release/solana-advanced-orca-reference',
        'solana-advanced/orca', 'orca_whirlpool', 'orca-whirlpools/cc683ec9-spl-static-1'),
}


def digest(path):
    return sha256(path.read_bytes()).hexdigest()


def vaults(state, zero):
    balances = (state['raw_vault0'], state['raw_vault1'])
    if not all(type(v) is int and 0 <= v < 2**64 for v in balances):
        raise ValueError('invalid native vault balance')
    return balances if zero else balances[::-1]


class Oracle:
    def __init__(self):
        self.evidence = {
            protocol: dict(binary=str(binary), binary_sha256=digest(binary),
                           harness=str(source),
                           files={name: digest(REFERENCE / source / name)
                                  for name in ('src/main.rs', 'src/lib.rs', 'Cargo.lock')})
            for protocol, (binary, source, _, _) in ENGINES.items()
        }

    def quote(self, pool: dict, zero: bool, amount: int, exact_out: bool) -> dict:
        if (type(zero) is not bool or type(exact_out) is not bool
                or type(amount) is not int or not 0 < amount < 2**64):
            raise ValueError('invalid native quote arguments')
        protocol = pool['protocol']
        binary, _, state, adapter = ENGINES[protocol]
        if (pool['chain_key'] != 'solana:localnet' or pool['token_behavior'] != 'standard'
                or pool['adapter_version'] != adapter):
            raise ValueError('unsupported native pool')
        request = dict(pool=pool, zero_for_one=zero)
        request['output' if exact_out else 'input'] = str(amount)
        command = [binary]
        if protocol == CPMM:
            method = 'quote-exact-out' if exact_out else 'quote'
            command.append(method)
        else:
            method = 'quote_exact_out' if exact_out else 'quote'
            request['action'] = method
        payload = (json.dumps(request, separators=(',', ':'), sort_keys=True) + '\n').encode()
        expected = self.evidence[protocol]['binary_sha256']
        if digest(binary) != expected:
            raise ValueError(f'{protocol} binary changed before replay')
        try:
            raw = subprocess.check_output(command, input=payload, timeout=20, stderr=subprocess.PIPE)
        except (subprocess.CalledProcessError, subprocess.TimeoutExpired) as exc:
            raise ValueError(f'{protocol} {method} failed: {exc}') from exc
        if digest(binary) != expected:
            raise ValueError(f'{protocol} binary changed during replay')
        result = json.loads(raw)
        if not isinstance(result, dict) or 'reverted' in result or 'fatal' in result:
            raise ValueError(f'{protocol} {method} rejected: {str(result)[:256]}')
        sold = result['amount_in'] if exact_out else str(amount)
        bought = result['amount_out']
        if not all(isinstance(v, str) and re.fullmatch('[1-9][0-9]{0,19}', v)
                   and int(v) < 2**64 for v in (sold, bought)):
            raise ValueError('invalid native swap amount')
        if exact_out and bought != str(amount):
            raise ValueError('partial native ExactOut')

        # Check the harness's projected vault movements independently of its
        # quoted amounts. CPMM ExactIn returns the state at the top level.
        if protocol == CPMM:
            updated = result['pool'] if exact_out else result
        else:
            updated = result['next_pool']
        before = vaults(pool[state], zero)
        after = vaults(updated[state], zero)
        if (after[0] - before[0], before[1] - after[1]) != (int(sold), int(bought)):
            raise ValueError('native projected vault delta mismatch')
        return dict(amount_in=sold, amount_out=bought, method=method, protocol=protocol,
                    pool_id=pool['pool_id'], zero_for_one=zero, binary_sha256=expected,
                    request_sha256=sha256(payload).hexdigest(), response_sha256=sha256(raw).hexdigest(),
                    projected_vaults_before=before, projected_vaults_after=after,
                    native_result=result)

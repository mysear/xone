# EVM continuation implementation plan

## Schema version

`1`

## Goal

Extend original-deployment fixed-H public-state execution and independently verified state/source/runtime evidence to remaining eleven EVM catalog records

## Write scope

- `integration/tools/acceptance/r01_public_catalog*.py`
- `integration/tools/acceptance/r01_public_catalog*.cjs`
- `integration/tools/acceptance/tests/test_r01_public_catalog*.py`
- `integration/test/source/deployment-catalog/evm-continuation-v2/**`
- `integration/artifacts/local/r01-public-*`

## Excluded

- Solana files and solana-rebuild
- Go/Rust source
- progress documents
- Makefile
- CI progress bindings

## Steps

1. Read-only capability capture on fresh explicitly finalized headers, retain primary/witness chain and genesis identity, code and EIP1967/proof observations
   - Chains `base`, `bsc`, `arbitrum`, `optimism`, `polygon`, `avalanche`
2. Test general fixed-H archive and callback helper, preserving no-public-writes, no-unrecorded-offline-reads and explicit local-helper deployment boundary
3. Execute actual original V2/V3/Slipstream pools using wrapped-native deposit from public funded sender, collect exact receipts, net recipient and trace storage boundary
4. Capture same-H account/storage proofs including custom clone implementations and verify independently against chain-native state-root header evidence
5. Replay existing public Standard JSON/compiler against newly observed factory/pool code, retaining all metadata and typed immutables
6. Generate a separate immutable manifest and strict finite scope, verify all negative cases and ordinary/OO suites. Deliver native CLI adapter requirements to main thread.

## Qualification

Full qualification requires successful chain-native header/body commitment verification, all lazy prestate proofs, exact source/runtime identity, explicit proxy/upgrade semantics, original-pool execution and actual net recipient. Partial positive facts cannot silently satisfy missing facets.

## Source policy

Credential-free public HTTPS reads only. No public transactions and no private key from user.

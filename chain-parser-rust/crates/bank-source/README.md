# Public self-hosted frozen-bank source

Progress and remaining work are tracked in the repository DEVELOPMENT_PROGRESS.md.
This is an implementation/interface description, not a separate progress ledger.

The current self-hosted source pairs Agave v4.4.1 with Yellowstone
v17.0.2+solana.4.4.1. Yellowstone bank-id block reconstruction
uses transaction/entry/sysvar conditions; it does not independently attest a
requested scope's final account bytes. The standard public Geyser interface has
bank-aware account/status callbacks, but no complete frozen-Bank scope read.
This crate therefore does NOT promote a provider's block counts, Completed,
Rooted alone, getBlock or getMultipleAccounts context into a scope manifest.

The supplied exact-version native patch installs these authority paths:

1. Native ledger initialization provides the actual GenesisConfig hash.
2. AccountsUpdateNotifierImpl passes every native account callback synchronously
   before transport delivery. The observer keeps bounded per-bank write versions.
3. The native transaction status sender passes committed primary signatures
   with their PoH or replay indices before sending to the status service.
4. Bank::freeze releases its commit-excluding write lock, then exports scope
   bytes through the immutable Bank::get_account, native bank_id, PoH blockhash,
   state hash and actual parent Bank. Missing callbacks/current-byte conflicts,
   wrong genesis, resource exhaustion and unknown parents refuse export.
   The native transaction indices must cover the frozen Bank's executed
   transaction count. An incomplete Bank can seed account state without
   certifying its transactions.

The normal Parser writes bounded expiring `.request` session/scope records.
The observer derives the requested public account keys from these records,
reads the real frozen Bank and writes normal independent manifests atomically.
The Parser still independently verifies its admitted dependency set, exact
source/session/bank ancestry, final versions and finalized stream barrier.
Version 3 also binds the ordered transaction signatures to the Bank's slot,
ID and blockhash. The Parser verifies that commitment before online commit
and when rebuilding a sealed segment. Formats 1 and 2 carry the older account
proofs and provide no independent ordered transaction commitment.

The first complete native frozen scope seeds parent state. For an unobserved account, zero in
that parent snapshot is an anchor-state token rather than a claim about a
historical native write. An actual notifier callback may itself have version
zero: Agave starts the counter there, and the exact observed value is retained. Every subsequent change
must have an observed native version and independently matching Bank bytes.
When the frozen account differs from its cached parent and no native callback
was observed, the observer skips that transition for live export and replay.
The trusted frozen read seeds the next Bank as a baseline. A native callback
that conflicts with the frozen read invalidates the observer's authority.
Account tombstones/missing dependencies refuse the scope. The observer must be
paired with the Geyser endpoint from the same patched validator process.

No private provider or token is required. Kernel dependencies deliberately omit
the parser, RocksDB and Solana SDK, avoiding Agave's native `links=rocksdb` conflict.

## Native install

Use clean Git checkouts of the Agave and Yellowstone commits in
`agave-4.4.1/source-pin.json`. The installer verifies both commits, hashes their
build and wire inputs, and writes the local crate's absolute path into the patch.
The Agave Cargo lock delta adds the observer and its existing locked dependencies.

```sh
python3 agave-4.4.1/apply.py --agave-root /path/to/agave --yellowstone-root /path/to/yellowstone
python3 agave-4.4.1/apply.py --agave-root /path/to/agave --yellowstone-root /path/to/yellowstone --apply
export XONE_BANK_SOURCE_CONFIG=/path/to/native-source.json
```

Use Rust 1.98.1 for both builds and keep the plugin and validator on this pair.
Their Geyser implementation uses the same published `agave-geyser-plugin-interface`
5.0.0. For historical v4.3.0 replays use the separate `agave-4.3.0/` pins and
installer. The two Yellowstone proto files are byte-identical across these pins.

The Agave 4.5.0 candidate uses the separate `agave-4.5.0/` pins and installer.
It pairs Agave's stable source with the pinned Yellowstone 18 candidate and
aligns its Agave inputs and Geyser interface dependencies. Check out both
upstream commits from `agave-4.5.0/source-pin.json`, then run:

```sh
python3 agave-4.5.0/apply.py --agave-root /path/to/agave --yellowstone-root /path/to/yellowstone
python3 agave-4.5.0/apply.py --agave-root /path/to/agave --yellowstone-root /path/to/yellowstone --apply
```

Build both candidate checkouts with Rust 1.99.1 and Cargo `--locked`.
Run the same-process validator test below against the resulting validator and
Yellowstone plugin before collecting mainnet evidence with the 4.5.0 pair.
The supported 4.4.1 installation continues to use its own paired binaries.

SourceConfig has `chain_key`, `genesis_hash`, `source_id`, `catalog_file`,
`manifest_directory`, `max_bytes`, `max_updates`, `max_banks` (>=2), and
`max_sessions`. Its paths must be shared with the normal Parser on the self-hosted
node. Its source_id/genesis must match the configured Geyser chain exactly.
Size `max_updates` and the Parser transaction budget for full Bank transaction
counts as well as selected account writes. The patched validator's transaction
status sender must be enabled for transaction-bearing Banks, as it is when its
Geyser transaction notifications are enabled.

This hook is synchronous and bounded. Select a small admitted scope; no node
throughput claim follows from the controlled tests. The first parent seed and a
subsequent bank are required. Genesis/archive boot are patched explicitly;
other validator boot paths must supply the same native genesis initialization
and refuse export if it is absent. No callback is inferred from wall-clock time.

Tests exercise the native observer independently of received protobuf bytes,
including repeated writes that the pinned Geyser full block deduplicates. V2
manifests carry those native observations as a separate durable evidence channel;
consumer receipt sequence numbers still count only actual protobuf frames.
Tests then send actual gRPC frames through the normal Parser and RocksDB owner ledger.
Patch applicability is checked against the public source files. These tests do
not build/run the full patched Agave validator or establish mainnet deployment
qualification; that requires the validator's build and operating environment.

For a single consumer, set `refs_endpoint` to the Parser's loopback
`/internal/chains/{chain}/source-refs`. `refs_token_file` authenticates the local
read. For two replicas sharing an exchange, use a distinct directory per native
source, enable `shared_reclamation` on both Parsers and the exporter, and run the
[two-peer mTLS reference bridge](../../../deploy/solana/README.md). The bridge
fetches both reference views for each request and returns `shared_reclamation_version: 1`.

The exchange filesystem must provide advisory locking across its nodes. Set
the exchange root's group to a GID shared by the exporter and both Parsers and
enable setgid inheritance on that root. Shared mode publishes requests and
manifests as `0640` and initializes `.xone-retention-locks` as `02770` with `0660`
stripe files. If an existing exchange has restrictive modes, correct their
group and mode in place under the approved retention procedure. Leave each
lock inode in place. A restart does not change the modes of existing artifacts.
GC keeps files when a reference read fails, its
authorization is uncertain, or a reader holds the stripe. Reclaim older unmarked
files through the authorized workflow after checking both readers' durable
references. Size the `max_banks` and `max_sessions` directory budget to cover
rotation and audit windows. Export pauses when the budget is exhausted.

The Parser's optional `yellowstone.<chain>.catalog_discovery` accepts one
`template_pool_id` with `token_pairs` or multiple entries in `templates`.
Each entry uses an active operator-approved pool as its template. Standard
pool addresses are derived from `token_pairs`. An entry in `explicit_pools`
supplies `pool_id` and `token_pair` for layouts that need the actual address,
such as a nonstandard CPMM pool, a custom-seed CLMM pool, or an adaptive
Whirlpool whose fee tier differs from its tick spacing. Mints use ascending
decoded bytes. Set `interval_ms`, `max_dynamic_pools`, and the chain's
independent `finalized_witness_rpc_urls`.

Discovery takes one spare native session and qualifies the full dependency
scope in a frozen Bank. The source attests each request's own accounts,
allowing existing scopes to continue while a new request seeds its parent.
Only a later normal frozen Bank and Yellowstone owner commit can publish the
pool. A discovered CLMM or Whirlpool pool whose tick leaves its window must
qualify the new dependency window in another frozen Bank.

An authenticated request to `/internal/chains/{chain}/discovery-evidence/{pool}/{phase}`
exports the earliest retained or latest proof with `phase` set to `first` or
`latest`. The export contains the original manifest bytes, effective catalog,
qualification policy, and recorded finalized witness. This evidence is stored
atomically with discovery. The proof budget uses the chain's `max_catalog_pools`
and `max_wal_bytes`. Under pressure it releases the oldest inactive pool's
proofs first. To replay an exported report without the owner database, use
`source-evidence-rust --verify-discovery --config FILE --chain KEY --evidence FILE --checksum SHA256`
with the independently retained digest of the full export.

Retained native banks are re-attested for new receiver sessions within the bank
and byte window; no old receiver sequence is reused. Configure that window to
cover the validator's finality lag plus receiver buffering. Initial manifest
availability is not inferred from a slot notification: the Parser keeps old raw
frames durable and waits for a qualified current manifest on the same session.

For scope expansion, a receiver with a `scope-warm-` session ID and an
explicit `from_slot` requests paced backfill. Each freeze normally publishes
up to four new manifests per such session, oldest eligible transition first.
Before evicting a Bank for count or byte limits, the observer extends that
batch through the last transition that would lose either endpoint, including
same-slot forks. Existing files do not count toward the batch. The session
keeps this policy after promotion. Remaining work waits for another freeze.
Legacy sessions and requests without a floor retain eager publication.
Older observers can serve these sessions eagerly without a wire change.

A reconnect can temporarily leave only the narrower subscription active.
The observer keeps the extra warm accounts until the earlier of the last
observed request expiry and five seconds from its last observation. A
narrower owner cannot renew that grace period. Active accounts always
take priority. If the remaining account budget cannot hold the entire
carryover, the observer drops it. Only active requests receive manifests.
When pending writes, transaction bytes or frozen state exceed the budget,
the observer drops optional accounts and purges their pending writes before
retrying active work. Re-registration starts a new observation generation.
A transition cannot bridge two generations of the same account even if the
final account bytes match.

## Same-process validator and parser acceptance

Set `require_native_transaction_witness: true` in the Parser's Yellowstone
configuration to require at least a v3 manifest for each live source, including
failover. Set `require_native_receipt_witness: true` to require at least v4. The v4
manifest binds each ordered transaction's execution error, fee, compute and
cost units, and lamport balances before and after execution to the frozen Bank.
Set `require_native_receipt_details_witness: true` to require v5. It also binds
CPI instructions, logs, token balances, loaded addresses, and return data to
the same ordered transactions. CPI and log availability is committed separately
from an empty recorded list.
Offline archive replay accepts older manifests and verifies the evidence present
for each version.

Build `solana-test-validator` from the patched `agave-validator` package and the
`yellowstone-grpc-geyser` library from the matching pinned Yellowstone commit.
Build both with `cargo +1.98.1 build --locked`, selecting `-p agave-validator
--bin solana-test-validator` and `-p yellowstone-grpc-geyser` in their respective
checkouts. Start the ignored
integration test from the repository root with absolute binary paths and the
checkout's Rust toolchain. The subshell keeps the test
build, ledger, manifests and logs in one temporary directory and removes it on exit.
The Agave patch also counts the leader's PoH entries before the final tick
completes the bank. Geyser uses that count for locally produced banks and the
existing replay count for banks replayed from blockstore. Yellowstone's full
block entry count check stays enabled on both paths.

```sh
(
  set -eu
  native_run=$(mktemp -d "${TMPDIR:-/tmp}/xone-native.XXXXXXXX")
  trap 'rm -rf -- "$native_run"' EXIT
  XONE_LIVE_YELLOWSTONE_VALIDATOR=/path/to/solana-test-validator \
  XONE_LIVE_YELLOWSTONE_PLUGIN=/path/to/libyellowstone_grpc_geyser.so \
  XONE_LIVE_YELLOWSTONE_OUTPUT="$native_run/run" \
  CARGO_TARGET_DIR="$native_run/target" \
  cargo test --locked --manifest-path chain-parser-rust/Cargo.toml \
    -p xone-solana-ingest --test normal_yellowstone \
    live_validator::native_validator_stream_publishes_consecutive_frozen_banks -- --ignored
)
```

The test creates a local ledger with Raydium CPMM and Orca Whirlpools fixtures
that share an intermediate mint. The validator writes the Clock sysvar. The test
starts the patched validator and pinned plugin in one process, then runs the normal Parser
against the loopback Yellowstone endpoint. It checks three consecutive
published banks in one stream session, compares the native manifests with each
published proof hash and the validator's finalized RPC history, and records
current finalized RPC account bytes. A local faucet transfer then changes a
tracked account's lamports. The test compares the resulting native write and
its transaction signature against finalized RPC in the same receiver session.
During a short interruption, a local TCP relay pauses delivery while the
validator finalizes another transfer to the tracked account. The Parser
reconnects from the last committed bank. For every recovered slot, the test
matches the owner journal to a session-scoped native manifest and finalized
RPC block, then checks the full parent chain. It verifies the transfer's
native write version, account fingerprint, transaction signature, and
balance inherited by the following bank. The output includes
`replay-verified-banks.json` and `replay-native-write.json`.
It then kills and restarts the validator on the same ledger, checks that the
Parser revokes the old scope, and verifies the new session's native proof,
finalized RPC block, and transferred balance.
On macOS, use the plugin's `.dylib` path.

To include the public quote API, set `XONE_LIVE_YELLOWSTONE_ROUTER` to the
absolute path of a `dex-router` binary built from the same checkout and
`XONE_LIVE_YELLOWSTONE_ROUTER_CONFIG` to the absolute path of its
`config/config-test.yaml`. The Router reads the Parser's HTTP development
journal. The test checks 12 address-free quotes at each stage of initial streaming, retained replay,
and validator restart. It verifies ExactIn and ExactOut in both directions on
Raydium CPMM, Orca Whirlpools and two-hop paths across both DEXs, checks the committed Parser reference, and
requires `NO_ROUTE` for the cross-DEX pair with a one-hop limit. During the
validator outage, all 12 requests must return HTTP 503 with `CHAIN_NOT_READY`.
The test writes temporary quote responses to `XONE_LIVE_YELLOWSTONE_OUTPUT`.

With both Router variables set, use the same command with the filter
`live_validator::native_validator_publishes_three_protocol_quotes` to verify
Raydium CPMM, Raydium CLMM and Orca Whirlpools in the same graph. The test
checks three consecutive native Banks, an account write, retained replay and
restart from the same ledger. Each live stage checks 16 address-free quotes.
The four CLMM quotes cover both directions for ExactIn and ExactOut. All 16
requests return `CHAIN_NOT_READY` while the validator is stopped. The account
fixtures use the local genesis epoch and the shared SPL Token program.

For a live scope change, use the same environment and a fresh output directory
with the filter `live_validator::native_validator_expands_two_to_three_protocol_quotes`.
Keep both Router variables set. The local catalog admits all three pools.
The Parser subscribes to CPMM and Whirlpools first, then requests CLMM through
`ensure-pool-scope`. This case connects directly to the local Yellowstone
listener so both subscriptions can run concurrently.

The initial request must return 503 while the extra accounts are unavailable.
The original generation must return 409 after promotion, and the current one
must return a receipt bound to its exact snapshot. Inspect `handoff.json`
for the committed pair and `handoff-rpc.json` for the validator's finalized
blocks. `before-quotes.json` and `after-quotes.json` contain 12 and 16
address-free estimates with their owner snapshots. Ordinary Bank publication
can advance the generation within either scope. The same local validator
provides the finalized RPC observations. Independent mainnet witnesses and
cross-node storage need separate verification.

Between the pending response and the first expanded baseline, the test
samples the Parser baseline, Router readiness and an original CPMM quote
at 500 ms intervals. Inspect `prewarm.jsonl` for completed samples,
`prewarm.json` for availability and failures, and `prewarm-owner.json` for
the journal evidence. Every successful observation must match its commit.
The old scope must quote at two or more distinct slots. A passing handoff
alone does not establish uninterrupted service.

For the expansion test, set `XONE_LIVE_YELLOWSTONE_STRICT_HEAD=1` to request
`statePolicy.consistency=HEAD` for both amount modes and the handoff samples.
The local fixture allows up to 64 slots between the confirmed head and
the finalized snapshot. It sets the Router age limit to 90 seconds and
caps the FAST request timeout at 200 ms so a rejected request can finish
before the next snapshot arrives. Use the repository Router test template.
These limits apply only to this local test.

Check `timing` and the response age fields against the snapshot timestamp
and `observedAtMs`. The first estimate on each side includes a
`zero_slot_probe` with the same request except for a zero-slot limit.
It must return 503 `STATE_TOO_OLD` at the same diagnostic watermark.
The test rereads the observed headers from the local validator into
`confirmed-heads.json`. The validator supplies both confirmation levels,
so this comparison cannot establish independent finality.

Each sample records the Parser phase, WAL generation, cursors and Bank slots
around the baseline, options and quote requests. Compare `before_baseline`
and `after_baseline` with `before_quote` and `after_quote`. These are separate
observations. The Router polls independently and can lag the Parser.
During normal publication, `VALIDATING_BANK`, `PUBLISHING_BANK` and
`CHECKPOINTING_BANK` distinguish local work from the finalized witness RPC.
The first planned handoff keeps its existing readiness checks while the
incoming subscription prepares its first publication.

Set `XONE_LIVE_YELLOWSTONE_CONTROL_ROUTER` to the absolute path of another
Router binary for a paired run. Both Routers use the same Parser and separate
listeners, state and logs. Each tick shares one baseline observation and
probes both Routers concurrently. Match `prewarm.jsonl` to
`prewarm-control.jsonl` by sample position and elapsed time. The second
Router's quote files, journal evidence and logs are under `control/`.
Swap binary assignments in a second run to check for startup order effects.

To sample the Parser independently of HTTP requests, set
`XONE_LIVE_YELLOWSTONE_PHASE_TRACE=1`. The expansion test records up to
28,000 samples from just before the scope request to the first expanded
baseline. After the follow-up quotes it writes `phase-trace.json`. Each
entry includes elapsed microseconds, phase and received, complete and
published slots. Weight observations by the actual time to the next entry.
The sampler targets 5 ms and skips missed ticks. Short phases can be missed.
A complete slot ahead of publication while `ASSEMBLING_UNCERTAIN` includes
the local manifest write before the witness check.

Within one Unix WAL session the writer keeps both directory handles for
the active WAL and its captured manifests. After the first parent sync,
the writer checks both directory identities around each installation.
Each new file and its containing directory are still synced. Replacement,
failure or a new session requires a fresh parent sync. This assumes the
existing exclusive WAL writer. Archive and scope-parent writes retain
their own syncs.

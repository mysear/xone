# Execution preparation

Internal Router component for dynamic account resolution, account/program/epoch/funding checks and unsigned transaction preparation. The adapters are pinned Meteora single-pool classic SPL / admitted transfer-fee Token2022 , pinned Raydium CP-Swap creator-fee classic SPL, pinned canonical/boost PumpSwap classic SPL, and static/rewards Orca Whirlpool classic SPL. Meteora supports ATA creation, WSOL funding, temporary-account refund and output unwrap. Raydium CP-Swap and PumpSwap classic SPL share explicit ATA creation, WSOL funding, temporary-source refund and output unwrap. Unwrap requires caller and recipient to match and uses a newly created temporary account; existing user accounts are never closed.

`quote-api` owns authorization, quote-cache selection, plan-hash verification, rate limits, current QuoteView checks and final quote-id commitment. It checks the view before and after calling this crate. `SolanaQuote` is the immutable selected quote input, not a caller-supplied HTTP DTO; `prepare_solana` also rejects inconsistent amounts/token direction/chain, invalid hashes and expired requests before RPC.

RPC reads and optional `simulateTransaction` are bounded; this crate never signs, sends transactions or handles wallet secrets. RPC simulation remains separate from independent production verification. Other protocol adapters must supply their own verified account layouts and instruction templates before capability flags are enabled.

`prepare_solana_captured` additionally returns an immutable `AccountSnapshot` from the same, single `getMultipleAccounts` response used for validation. It retains observed slot, chain/genesis and explicit null accounts, including Rent and all compiled message dependencies. HTTP responses expose only its hash/summary, while the server retains the raw capture for optional independent SBF execution. Capture is discarded on blocked or failed preparation. A same-context RPC capture does not establish historical consensus-bank identity or production verification.

PumpSwap binds caller and recipient to the declared model user and supports original `sell`, `buy`, and `buy_exact_quote_in` instructions with volume tracking disabled as modeled. Sell-target ExactOut uses the original fixed-input/minimum-output instruction; actual credit and its surplus are retained separately from the plan minimum. `quote-api` includes `minBuyAmount` in the preparation commitment for accurate final receipt checks. Full captured ProgramData closures remain bounded at 16 MiB per capture/input; the aggregate cache byte budget remains 32 MiB.


Pump native SOL classic curve additionally treats sourceNativeSol/destinationNativeSol as explicit asset bindings. The native side's legacy sourceTokenAccount/destinationTokenAccount field identifies the declared user System account, while the SPL side identifies an existing classic token account. Caller, recipient and fee payer equal that user. Buy funding covers the maximum native input plus network fee; sell only requires the fee upfront. Actual native trading deltas remove the fee from debit or add it back to credit. sell/buy/buy_exact_sol_in; buy may explicitly initialize its canonical destination ATA, topping up only the missing rent for absent or empty System-owned addresses; no implicit WSOL conversion or migration transaction.


For canonical ATA initialization, destinationMinimumRentLamports records the RPC rent minimum, destinationPrefundedLamports records an existing empty System account's lamports, and rentLamports records only the payer top-up. Native settlement treats the pre-initialization System account as zero tokens; its after account must be the expected initialized SPL mint/user. These fields are committed with the actual create+swap wire. Other preexisting owners, executable accounts and nonempty System data are rejected.


Orca classic static/rewards use the original legacy swap with one signer, exact input/output, an explicit 1,400,000-unit ComputeBudget limit and the captured native ComputeBudget program. Every Pool and fixed/dynamic tick-array pricing byte is checked against the selected QuoteView. Directional array selection matches the original shifted B-to-A search and three-array limit; one/two-array source windows repeat the last observed account to fill ABI slots, relying on original key deduplication. No outside-window array is fabricated. Classic funding supports explicit ATA, WSOL top-up, temporary refunds and unwrap. Captured WSOL vault donations are retained as lamports, without synchronizing or rewriting the vault. Adaptive Oracle profiles and Token2022 swap instructions require separate execution adapters. Progress and qualification remain in the root development ledger.

The existing adaptive/adaptive-rewards/adaptive-dynamic classic SPL profiles use the same legacy swap with a writable initialized Oracle. Preparation compares all 254 Oracle bytes, including the 16/16/128-byte reserved ranges, its Whirlpool binding and the original account owner. Independent SBF admission independently reconstructs the Oracle and requires the compiled write privilege. Bank fixtures align the selected slot and real program/Token code closure explicitly; their controlled clocks, mint/PDA transformations and user funds do not establish historical consensus. Current qualification is recorded only in the root progress ledger.

Classic Raydium CLMM static/rewards/token-fee profiles use the pinned `swap_v2` instruction. Preparation validates the complete 1544-byte Pool, 4483-byte Observation, every declared 10240-byte tick array, configuration fees, seeds, mint/vault identity, Clock and program closure. Original unused owner/padding bytes and inactive order cohorts are retained; active order quantities, unknown fields and undeclared combinations require separate adapters. Declared dynamic fee/bitmap/custom-seed state is described below. The ancillary Token2022 program has its own explicitly admitted code digest and does not permit Token2022 assets. The captured original Memo bytes are explicitly loaded rather than using the local VM's different bundled program. Classic funding options and the original WSOL vault donation remain separately reconciled.

Declared bitmap/custom-seed/dynamic profiles extend that classic-token template with their complete state. The 1832-byte bitmap extension binds the pool, PDA and both 112-word sides. Nonzero custom seeds participate as u16 little endian in the original Pool PDA and bump. Dynamic fees bind all 34 original state bytes plus the remaining zero reserved tail; they never read request-supplied fee parameters. The extension is a writable first remaining account before the original directional arrays. Advanced model qualification is separate in the root progress ledger; orders, Token2022 assets and undeclared combinations remain rejected.

Independent SBF hosts retain at most two verified Python code images per
constructor thread; no account bank, permission semaphore or execution limit is
shared by that retention. Every engine still hashes the configured source files,
and reuse compares the retained files byte-for-byte with those just-validated
bytes and with the compiled worker. Unix materialized files are read-only;
source or retained-image changes reject instead of silently rebuilding. The
constructor-thread cache is released with the thread, while active engines hold
an owning reference. This removes repeated cold code-file creation in multi-API
hosts without changing compute limits, production deadlines or evidence hashes.
Worker failure logs contain bounded I/O counts and child exit state, not account
or transaction content. Such diagnostics are not execution evidence.

The explicit EVM `evm_rpc` resolver consumes the already bound ExactIn or ExactOut
plan plus an operator supplied RPC/executor/token identity configuration. It
collects one block-hash pinned observation set, checks the complete declared V2
state, and rechecks canonical block and live nonce after reading balances and
allowance. Call count, aggregate response bytes and total duration are bounded;
redirects, retries and number-based state-read fallbacks are disabled. Errors do
not contain the provider URL or server error messages. An unpredictable unknown
block control checks balance/nonce/code/storage/call selector methods.
For Router02 and Pancake V3, each of the five reads must reject the unknown
hash explicitly. Successful replies and unrelated RPC errors both stop
preparation. A provider that uses an unrecognized error format will also fail
this check. The public observation keeps only an error marker.

This produces `HASH_PINNED_RPC_OBSERVATION` evidence. It does not verify consensus,
a current hardfork fee model, full L2 fees, or independent execution. The server
retains no private key, performs no signing and sends no transaction. The API is
`POST /v1/quotes/{id}/prepare-evm`; the JSON request contains decimal-string
`gas_limit`, `max_fee_per_gas`, `max_priority_fee_per_gas`, and `max_network_fee`.
The runtime capability `execution.evmPreparation` is separate from the qualified
Solana preparation and wallet interfaces. Unsupported pools or missing configured
code identities fail closed; funding/approval blockers return no unsigned wire.

### Prepare a DirectV2Swap transaction

An administrator can send `POST /v1/quotes/{id}/prepare-direct-v2` for a
current single-pool quote on BSC Pancake V2, Base Aerodrome V2 volatile or
Optimism Velodrome V2 volatile. The request accepts the same four decimal
strings as `prepare-evm`. The server takes the payer, recipient, pool,
amounts and deadline from the cached quote. Clients cannot supply a clock,
RPC endpoint, executor or calldata.

The feature is disabled by default. Under `api.direct_v2_preparation`,
configure an entry keyed by `evm:56`, `evm:8453` or `evm:10`. Each chain
needs a genesis hash and a single HTTPS RPC URL. Loopback testing also
accepts HTTP on `127.0.0.1`. Configure the following fields from reviewed
deployments.

| Field | Meaning |
| --- | --- |
| `executor`, `executor_code_sha256` | DirectV2Swap address and runtime digest |
| `factory_code_sha256` | Pool factory runtime digest |
| `pool_code_sha256`, `token_code_sha256` | Address-to-runtime-digest maps for admitted pools and tokens |
| `max_allowance_code_sha256` | Optional subset of token pins that preserve maximum allowance |
| `token_storage_layouts` | Optional token address map for DirectV2 receipt balance and allowance proofs |
| `op_oracle_code_sha256` | Required on Base and Optimism, omitted on BSC |

Each `token_storage_layouts` entry needs a `code_sha256` equal to the
same address's `token_code_sha256` pin and two distinct unsigned 32-bit
integers, `balance_slot` and `allowance_slot`. Use the Solidity mapping
base slots for `balances[owner]` and `allowances[owner][spender]` from
the reviewed runtime. Both must store plain uint256 values directly,
except for the pinned Base and Optimism USDC profiles below. Exclude all other proxies,
packed balances, rebasing tokens and custom key schemes.

Base token layouts use the deployed code at block 63,180,533.

| Token | Runtime SHA-256 | Balance / allowance slots |
|---|---|---|
| WETH `0x4200000000000000000000000000000000000006` | `667c900c2c6da80d452501a9c6332e046384a0c438c3334ce6f71c86dd7b8735` | 3 / 4 |
| USDC `0x833589fcd6edb6e08f4c7c32d4f71b54bda02913` | `98d785fcb1bf847f287adc2310759fd94cc13e754b974bc72131382e8266f607` | 9 / 10 |

DirectV2 preparation requires both Base runtime pins above whenever those
tokens appear on either side, even without receipt layouts. For USDC, the
Router also checks the full 32-byte implementation pointer and the deployed
implementation SHA-256
`dcb3b7ca28662970d0a7cdad420e529fb837d7bf8a246b1a680c20e153db79e8`.
It requests both values at the canonical quote hash and requires the provider
to reject an unknown block hash for each read. These RPC observations rely on
the configured node. The same proxy runtime cannot be admitted as a plain
token at a different address or on another chain.

For Base USDC the browser verifies the proxy pointer at
`0x7050c9e0f4ca769c69bd3a8ef740bc37934f8e2c036e5a723fd8ee048ed3f8c3`
and the implementation account at `0x2ce6311ddae708829bc0784c967b7d77d19fd779`
against the same root. The required implementation code Keccak-256 is
`0x11b75a237997ab8328f65b2d5a55c10f0346d0a175741ed42ddf4f2c66b9e873`.
After verifying the whole word, only balances exclude the blacklist flag
in bit 255. Allowances retain all 256 bits. An upgrade requires a new review.
Base fixture exports use these archived runtimes with synthetic state.
BSC and Optimism fixtures use synthetic layouts and code.

For Base WETH, include its runtime digest in `max_allowance_code_sha256`.
Leave Base USDC out of that map. At an initial allowance of `2^256 - 1`,
the archived WETH preserves the allowance and USDC deducts the actual input.
Preparation rejects a conflicting mode with `EVM_RPC_ALLOWANCE_POLICY`.
Both tokens deduct the actual input from finite approvals in either mode.

The following runtime pins activate the corresponding archive checks on
Optimism and BSC. Other reviewed versions keep their configured policy.

| Chain and token | Runtime SHA-256 | Balance / allowance slots | Maximum allowance |
|---|---|---|---|
| Optimism USDC `0x0b2c639c533813f4aa9d7837caf62653d097ff85` | `82b9f5bf79f2088c128f6881cad81e6d0996ddf79289b2bde7186fe2e55113aa` | 9 / 10 | Decrement |
| Optimism WETH `0x4200000000000000000000000000000000000006` | `8d75f3282b593592820b73745d79e2efb2dd9e7cf802bafac540f0d07d0caaa6` | 3 / 4 | Preserve |
| BSC USDT `0x55d398326f99059ff775485246999027b3197955` | `a5a6d887c581c25cba4104e4281a530044ba59d718e62cdaa80ef89900299d50` | 1 / 2 | Decrement |
| BSC WBNB `0xbb4cdb9cbd36b01bd1cbaebf2de08d9173bc095c` | `e96eee25c3a063ffcfbe4ae2aa2c44e5c99ddf236adb7828676f6fd7f8605742` | 3 / 4 | Preserve |

For the Optimism USDC proxy, preparation checks the same pointer slot as
Base, expecting `0xded3b9a8dbedc2f9cb725b55d0e686a81e6d06dc` with SHA-256
`56bcfc1eb945d424ca7645b9f39728d73b70c204090a74aab4a66f41c8a0edea`.
The signed settlement verifier requires BSC USDT to emit an Approval with
the remaining allowance immediately after the input Transfer. The other
archived tokens emit only Transfer during transferFrom.

The pool descriptor publishes only its configured assets under
`execution.directV2Router.tokenStorageLayouts`, keyed by token address
with `codeSha256`, `balanceSlot` and `allowanceSlot`. Omitting layouts
keeps preparation available. Browser verification of mined transactions
requires both layouts and a node providing historical storage proofs.

For an eligible pool, the administrator's `/v1/quote-options` entry
advertises `execution.directV2Preparation` and
`execution.directV2PreparationEndpoint`. Check `ready` and `blockers`
before using `unsignedTransaction`. Verify `requiredInput`,
`callerApproval`, `allowancePolicy` and `recipient` against the intended
swap. The outer `preparationHash` commits to the API response without
that field. Retain `component.preparation_hash` independently for the
DirectV2 signed transaction verifier, together with `component`,
`fundingObservation` and `feeContext`. This call leaves the Router02
and Pancake V3 worker preparation cache unchanged.

Retain the pool's `execution.directV2Router` from the same quote view.
Match the response's executor and pool state hash to this entry. Use the
sell token address to look up its runtime digest and allowance mode in
`tokenCodeSha256` and `allowanceModes`. Discard a preparation when the
view changes or the quote expires.

For Base and Optimism, check the oracle digest and the fee breakdown in
`opFees`. The reserve adds the execution reserve, the L1 upper bound
and the operator fee. The L1 estimate is informational and must not be
added again. A budget below this sum fails with
`PREPARATION_EVM_FEE_BUDGET`. Insufficient native balance yields a
blocked preparation without a transaction. An earlier funding blocker
can prevent the oracle calls, in which case `opFees` is null.

The caller must approve the executor for the actual input. For ExactOut,
the unspent portion of the input budget stays with the payer. A funding
blocker yields no unsigned transaction. A ready response describes a
fixed-block RPC observation. It does not establish independent simulation,
production approval or final settlement. The endpoint never signs or
broadcasts a transaction.

### Simulate a prepared Router02 swap

For a ready Router02 transaction with a matching local EVM bank, send an
empty administrator POST to `/v1/quotes/{id}/preparations/{hash}/simulate-evm`.
Use the API preparation hash. The worker reads the caller's allowance for
the prepared spender. The Router compares this value with the observation
used to prepare the transaction. For ExactOut, the required allowance
covers the input limit, including unused budget. The simulated debit can
be smaller. Unused budget stays in the caller's account.

On success, `costs.callerApproval` reports the local observation with
`authority: PROVIDED_LOCAL_STATE`. A zero `costs.approvalNative` means
the simulated call required no additional approval transaction. It says
nothing about current allowance or fees for a later on-chain execution.

### Simulate a prepared BSC Pancake V3 swap

After `prepare-evm` returns `ready: true`, send an authenticated administrator
`POST /v1/quotes/{id}/preparations/{hash}/simulate-evm` with an empty body
to the same Router. Use the API `preparationHash` for `{hash}`. This call
requires no signature. A new preparation, expired quote or replaced view
can invalidate the cached transaction.

The Router needs a matching `revm-fixture` source for `evm:56` in addition
to `api.pancake_v3_preparation`. For a file-free deployment, use the
[prepared RPC profile](#run-without-a-state-file). For file-backed replay,
pin the Pancake V3 executor in the state
bundle and allow its target in the simulation configuration. Supply the
account and storage reads for the quoted swap, including explicit zeros.
The local Shanghai execution block must extend the quote block. The RPC
state root must match the supplied anchor unless proof-based refresh is
requested below. Comparing roots alone does not prove
that the account data belongs to that root.

For a cryptographic check of the supplied accounts, send the following
JSON body to the same prepared Pancake endpoint.

```json
{"checkPancakeSourceState": true}
```

The Router requests EIP-1186 proofs from the configured BSC RPC for every
account and storage slot in the local fixture. It checks account existence,
nonce, balance, code hash and storage values against the source header's
state root. A missing proof or a changed source block fails the request.
The check is optional. An empty body or `{}` keeps the local replay path.

When requested, require `sourceAccountProofs` with the preparation's
`blockHash` and `stateRoot`, account and slot counts, and authority
`RPC_OBSERVED_HEADER_STATE_ROOT`. The Router relies on the RPC for the
header itself. `headerHashVerified` remains false. The proofs cover the
source state, which excludes the simulated child block and its settlement.

To bind that state root to the quoted block hash, request both checks.

```json
{"checkPancakeSourceState": true, "checkPancakeSourceHeader": true}
```

The Router recomputes the Keccak-256 hash of the RLP-encoded source
header before reading account proofs and again after the last proof.
Both hashes must match the block pinned by the quote and preparation.
Requesting the header check alone fails. Require
`sourceAccountProofs.headerHashVerified` to be true and `authority` to be
`HASH_VERIFIED_HEADER_STATE_ROOT` in this mode. Reject a weaker response.
This verifies the commitment to the state root. It does not establish
validator consensus, chain finality or the simulated child block's fork rules.

If the bundle already describes the quoted block and the required reads,
but its account values are stale, refresh them for one simulation.

```json
{
  "checkPancakeSourceState": true,
  "checkPancakeSourceHeader": true,
  "refreshPancakeSourceState": true
}
```

The Router pins the state root from the preparation and fills a private
copy of the bundle with balances, nonces and storage values from verified
proofs. It retains the configured addresses, bytecode, slot keys and
execution environment. It cannot discover missing reads or move a quote to
a different block. The configured bundle stays unchanged. Require
`sourceAccountProofs.refreshed` to be true for this request and use the
returned `bundleHash` to identify the actual input to the worker.

To reuse the template at a different quote height, request a block context
refresh as well. The RPC must already have the direct successor of the
quoted block. A missing successor fails the request.

```json
{
  "checkPancakeSourceState": true,
  "checkPancakeSourceHeader": true,
  "refreshPancakeSourceState": true,
  "refreshPancakeBlockContext": true
}
```

The quoted block H remains fixed. The Router rebuilds the source anchor
from H, verifies the H+1 header and its parent link, and checks both headers
again after fetching account proofs. Budget for two extra block reads and
an additional proof if the fee recipient is missing from the template.
The worker uses the successor's timestamp, fee recipient, gas limit, base
fee and mix hash in its local Shanghai environment. Only H is supplied for
historical block hash reads. Supply the required storage keys in the
template or enable discovery below.

Require `sourceAccountProofs.executionContext` with scope
`H_PLUS_ONE_SHANGHAI_PROJECTION` and authority `HASH_VERIFIED_BSC_HEADER`.
Check that its parent hash matches the quote and its base fee and coinbase
match the worker result. The successor supplies block fields only. This
replay does not establish inclusion, ordering, BSC consensus rules or finality.

To discover storage keys for a prepared swap, use a BSC RPC that supports
`eth_createAccessList` and historical `eth_getProof` at the quote height.
Provide the pinned router, factory, pool and token code in the template
or select the empty-account configuration below.

```json
{
  "checkPancakeSourceState": true,
  "checkPancakeSourceHeader": true,
  "refreshPancakeSourceState": true,
  "refreshPancakeBlockContext": true,
  "discoverPancakeStorage": true
}
```

The Router combines the Pancake storage layout and template keys with
eight access lists for the swap, six balance reads and the caller's
allowance. These RPC calls share the proof budget. The lists supply hints
only. The Router verifies the values against the quoted state root and
does not add an access list to the prepared transaction. An incomplete
read set can still cause the worker to reject the simulation.

Require `sourceAccountProofs.storageDiscovery` with scope
`PANCAKE_V3_ACCESS_LIST_AND_LAYOUT` and `accessListCalls` equal to 8.
`addedSlots` counts the unique keys added to the template for this request.

#### Run without a state file

For BSC Pancake V3, the following Router configuration fragment enables
simulation without a template, initial block or transaction parameters.
Keep the BSC chain entry, canonical genesis, one RPC URL and the
`api.pancake_v3_preparation` token code digests and RPC budgets.

```json
{
  "simulation": {
    "backend": "revm-fixture",
    "rpc_url": "",
    "allowed_targets": [],
    "max_gas": 15000000,
    "max_state_reads": 20000,
    "timeout_ms": 20000,
    "max_state_bytes": 8388608,
    "max_instructions": 2000000,
    "max_memory_bytes": 16777216,
    "concurrency": 1,
    "evm_profiles": {
      "evm:56": {
        "pancake_prepared_rpc": true,
        "allowed_targets": ["0x1b81d678ffb9c0263b24a97847620c99d213eb14"]
      }
    }
  }
}
```

Omit `state_file` at both levels. Use the storage discovery request above
with all five flags. The Router builds each simulation from the selected
preparation, the quoted block, its direct successor and verified account
proofs. This profile only supports prepared Pancake simulations. It does
not enable verified quotes or authorize signing or submission.

#### Reuse code from the RPC preparation

To avoid maintaining a separate copy of each pool's bytecode, configure
`fixture.accounts` as `[]` **before** requesting `prepare-evm`. Keep the
valid BSC anchor, Shanghai environment, block history, transaction context,
executor identity and allowed target in the configuration. The executor,
pool and token code digests are still required. A partially populated
template never opts into code replacement.

When `execution.pancakePreparedCodeRequired` is true, use the five flags
above. The Router retains the five canonical block-hash-scoped code reads
with that preparation. The cached bytes count against the shared
preparation budget. The simulation checks the pinned code digests and
verifies account code hashes against the quoted state root before execution.
It does not write the code back into the configured file.

Require `sourceAccountProofs.preparedCode` with scope
`PREPARATION_RPC_CODE`, `contracts` equal to 5 and `preparationHash`
equal to the API preparation hash under review.

Check `apiPreparationHash`, `rpcPreparationHash`, `bindingHash` and
`preparedExecution` against the reviewed transaction. A successful result
describes execution against `PROVIDED_LOCAL_STATE`. Its fee scope is
`LOCAL_EVM_ONLY` and `verified` stays false. It grants no production
qualification and does not submit a transaction.

### Recheck a Pancake simulation before wallet signing

Successful prepared Pancake simulations with a verified successor header
return `simulationReviewHash`. Compute the canonical SHA-256 digest of the
object containing `quoteId`, `apiPreparationHash`, `commitmentHash` (from
`preparedExecution.commitment_hash`), `bundleHash`, `workerHash` and the
entire `sourceAccountProofs` object. Compare it with the returned digest.

After the wallet checks the chain and the reviewed transaction, an
administrator can call
`POST /v1/quotes/{id}/preparations/{hash}/review-evm` on the same Router
with the single JSON field `simulationReviewHash`. Use the API preparation
hash in the path. Check the echoed quote ID, preparation hash and review
hash. Both `productionReady` and `submitted` must be false.

The Router checks the current cached preparation and its most recent
simulation. Replacing the preparation invalidates the review even if the
new transaction bytes are identical. A subsequent successful simulation
resets the in-memory review confirmation. The check does not write to the
receipt journal, reserve chain state or guarantee execution.

### Verify an externally signed EVM preparation

For a ready Router02 or Pancake V3 preparation, an administrator can call
`POST /v1/quotes/{id}/preparations/{hash}/verify-evm` on the same Router.
Use the quote ID and the API's `preparationHash`. Send two required JSON string
fields, `transactionHash` (32 bytes) and `signedTransaction` (the complete
signed type 2 transaction), both lowercase hex with a `0x` prefix. Only send a
signed transaction to a trusted Router over a protected connection. Anyone
with the signed bytes can relay them. Keep request bodies out of access logs.

For a reviewed Pancake simulation, repeat `review-evm` after the wallet
returns and before forwarding any signed bytes. If the review fails, stop
and obtain a fresh simulation. Include the same `simulationReviewHash`
in `verify-evm` and require the matching digest in its response.
The Router checks that the current preparation has a successful review
for that digest, including after any asynchronous policy check. Omit the
field for the original manual flow. An explicit null is invalid.

The Router verifies the transaction hash, recovers the quoted payer and compares
the signing payload byte for byte with the cached unsigned transaction. It
rechecks the quote, view, state policy and preparation before returning
`quoteId`, `preparationHash`, `transactionHash`, `signer`, `signatureVerified=true`,
`templateMatched=true`, `submitted=false` and `productionReady=false`.
A new preparation replaces the previous one, including when the new funding
check reports blockers. After cache loss or expiry, obtain a fresh quote and
review the new preparation before signing.

The endpoint neither stores nor broadcasts the signed bytes. It does not
refresh balances, allowance or nonce, attest chain-specific fees, run the
independent simulation, or establish settlement.

For a prepared BSC Pancake V3 single-pool swap, add the optional boolean
`persistBinding` to register the verified terms in the Router's local
[receipt journal](../../README.md#保存和找回-bsc-回执). It defaults to false.
When true, the Router must have a journal and returns a `tracking` row.
For a new hash, `REGISTERED` means signature verification succeeded and
the terms were saved. It says nothing about whether a wallet sent the
transaction. An earlier receipt keeps its observed status. Registration
requires the current quote and preparation, even when retrying. If the
response was lost, check the tracked list before requesting another signature.

When both `persistBinding` and `simulationReviewHash` are supplied, also
check `tracking.registration.simulationReviewHash`. The digest identifies
the simulation reviewed on this Router. It is not part of the signed
transaction and does not attest to actual execution or settlement.

### Pancake V3 local replay

The [Pancake V3 preparation test](../quote-api/src/evm_preparation/tests.rs)
uses the BSC SwapRouter and factory runtime bytes in
[`test/fixtures/evm/pancake-v3`](../../test/fixtures/evm/pancake-v3).
These came from read-only `eth_getCode` calls at `latest` on
`https://bsc-dataseed.bnbchain.org` on 2026-12-13. Their SHA-256 digests
match the executor identity pinned in the execution plan. The loopback
provider returns controlled pool, token, account and call results. The
fixture checks the preparation protocol and signature binding, without
executing the downloaded bytecode or establishing a BSC historical state.

Run from the repository root with an empty output directory. The first
command inside the subshell exports ready and allowance-blocked responses for
both token directions and quote kinds. The frontend check mutates the
observations and recomputes the response hashes before checking rejection.

```sh
export XONE_PANCAKE_PREP_DIR="$(mktemp -d)"
(cd dex-router && cargo test --locked -p xone-quote-api --lib -- evm_preparation) &&
  node frontend/test/pancake-preparation.mjs
```

### Signed Pancake V3 execution in a local VM

Run this separately with Node, the integration stable-reference dependencies,
and a fresh output directory. The signed test passes the pool and token code
digests through quote preparation before asking the Router to authenticate the
temporary signature. Signed bytes travel to the local VM through a pipe. The
exported preparations contain unsigned data only.

The default payer is random. For subsequent Pancake browser and wallet
replays, set `XONE_PANCAKE_BROWSER_FIXTURE=1` before generating the VM
export, including the worker run below. This selects a publicly reproducible
test account for the isolated VM. Never fund this account or broadcast the
test transactions. The browser fixtures sign in memory from the unsigned
template and never need the random payer's key.

```sh
export XONE_PANCAKE_PREP_DIR="$(mktemp -d)"
export XONE_PANCAKE_SIGNED_VM="$PWD/integration/tools/acceptance/pancake_prepared_vm.cjs"
(cd dex-router && cargo test --locked -p xone-quote-api --lib -- \
  evm_preparation::tests::pancake_prepared_signed_vm --ignored --exact --nocapture) &&
  node frontend/test/pancake-preparation.mjs
```

The [pool image](../../../integration/tools/acceptance/pancake_prepared_pool.cjs)
uses the archived Pancake V3 implementation with constructor parameters for
the controlled pair. The [VM replay](../../../integration/tools/acceptance/pancake_prepared_vm.cjs)
uses the pinned Router and factory with test ERC-20 ledgers. The approval
failure case reduces the allowance to one unit below the actual debit.
For exact output that debit can be smaller than the approved input ceiling.
The local block, base fee, account funding and no-LM pool state are controlled.
The [wallet adapter](../../../frontend/test/pancake-wallet-vm.mjs) checks
the browser signing request against the prepared transaction before returning
the disposable signature already verified by the Router. It resolves canonical
hash selectors to local heights and uses fixture headers for genesis and the
quote anchor. The wallet must refuse to sign after a nonce change, either
factory mapping is cleared, an LM hook is enabled, or approval falls short.
For exact output, separate checks reduce approval and token balance to one
unit below the input ceiling. The simulated swap still succeeds at the quoted
debit, but the wallet must reject both requests before signing.
The revert check reuses the earlier signature in the isolated VM only.
The run does not send a transaction to BSC or attest real BSC finality.

### Replaying the prepared swap in REVM

The same test also runs the Rust simulator on the original quote plan and
the local pre-swap accounts. Ganache supplies the contract code and storage
values. The Rust side reconstructs the swap from the plan and checks its
execution against the Ganache receipt. Missing state must fail the replay,
including a missing slot whose expected value is zero.

Inspect `$XONE_PANCAKE_PREP_DIR/pancake-revm.json` for the four replay
summaries. Match each transaction hash to the Ganache receipt and compare
the log digest, gas used, caller debit, recipient credit and native fee.
For exact output, the unused input stays with the caller. It is recorded
separately from a refund.

Both engines use Shanghai rules for this controlled comparison. The fixture
uses the quote's synthetic source block and a child execution environment.
It does not prove a BSC state root or reproduce the BSC mainnet fork rules.
The HTTP preparation and production verification flags remain unchanged.

To include the HTTP handler and a separate Router worker process, run from
the repository root with a fresh directory. The worker receives the plan,
the pinned local state, funding and the unsigned preparation. It does not
need the signed transaction used in the Ganache comparison.

```sh
export XONE_PANCAKE_PREP_DIR="$(mktemp -d)"
export XONE_PANCAKE_SIGNED_VM="$PWD/integration/tools/acceptance/pancake_prepared_vm.cjs"
export XONE_PANCAKE_WORKER="$PWD/dex-router/target/debug/dex-router"
(cd dex-router && cargo build --locked -p dex-router --bin dex-router &&
  cargo test --locked -p xone-quote-api --lib -- \
    evm_preparation::tests::pancake_prepared_signed_vm --ignored --exact --nocapture) &&
  node frontend/test/pancake-worker.mjs
```

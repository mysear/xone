# Normal Yellowstone and owner scope transactions

Implementation status and remaining work are tracked only in the repository's
DEVELOPMENT_PROGRESS.md, maintained by the main thread. This document defines the
Rust interfaces, authority rules and operating constraints.

## Inputs and authority

`Config.yellowstone` is optional per chain and consumes the pinned upstream
`10f0af69d150637d8e3eaaf83b179d640988dd3c` wire interface. The self-hosted
Yellowstone `v17.0.2+solana.4.4.1` pin ships the same two proto files byte for byte.
Normal ingestion requests
finalized full blocks and commitment-filtered finalized slot barriers. A public
self-hosted source needs no token; hosted token_file is optional. Original proto
files are unmodified. Transport ACK is exact durable protobuf reception, not
account completeness. Neither provider counts nor RPC context is a bank proof.

The public native source implementation is `crates/bank-source`. Its Agave
v4.4.1 patch observes native account callbacks before Geyser delivery, then reads
scope bytes from the immutable Bank after the freeze commit-excluding lock. It
checks the actual native genesis, bank ID, PoH blockhash, state hash and parent.
A standard Geyser-only process cannot supply this native read and refuses the
independent completion contract. See that crate's README and source-pin.json.

The normal subscription atomically registers an expiring `.request` containing
its source/session, current admitted catalog identity/revision and exact public
account keys. The native observer generates independent bank manifests; no
user-authored manifest or private supplier is required for the self-hosted path.
The first observed frozen bank seeds parent state. Retained immutable native
banks can be re-attested for a new receipt session. The producer bank/byte window
must cover validator finality lag and receiver buffering. A durable finalized
frame can arrive ahead of its native manifest during startup, steady-state
ingestion or replay. The Parser holds the exact frame and suspends any published
scope while waiting for the matching manifest in the same session. It can keep
appending subsequent frames to the WAL up to the configured byte and record
budgets. Only their cursors are retained by the wait loop. The parser reads
them back in order after the required proof is available. Buffered frames can
answer validated pings and advertise a newer finalized boundary, but remain
ineligible for assembly until their turn. A newer finalized boundary withholds
publication of intermediate Banks. Finalized notices are compared as soon as
their frames are durable, including during the manifest wait. The bounded
notice window keeps the last published slot and pending slots. A second Bank
identity or inconsistent parent at the same finalized slot invalidates the
source session before any pending Bank can publish.

During HEAD_FIRST startup, a newer buffered finalized Bank with a matching
native manifest can supply the initial anchor. Earlier unqualified frames remain
in the WAL and their slots remain eligible for historical repair. An admitted
replay still needs every intervening parent transition. Live waits
use the smaller of the connection and idle timeouts, and any earlier finalized
boundary deadline takes precedence. An expired wait requires a new session.
Proof identity, signature and authority read failures stop the attempt.
Pre-observation parent rows
use explicit anchor-state version 0, not a historical native-write claim. Later
changes require observed native versions and independently matching Bank bytes.
The native Bank destructor calls `drop_bank(bank_id)` for the precise destroyed
identity, releasing only its pending unfrozen observations. Frozen parent proof
caches survive destruction of the Bank object; integrity/resource poison is never
cleared by cleanup. Dead/root pruning reaches this hook through actual native
Arc destruction, without slot-order or root-count inference.
Native manifest V2 also contains the complete synchronous notifier write set.
The pinned provider's full block deduplicates accounts to their final version;
the assembler admits the native observations as separate authority evidence,
without inventing received gRPC frames or weakening its write-count barrier.
For a retained replay, the Parser includes the requested `from_slot` in the
native session request. The exporter emits manifests for banks at or above that
slot and includes the original parent state in each manifest. Requests without
`from_slot` retain the original scan of available transitions. Roll out the
exporter with support for `from_slot` before enabling the updated Parser.
The consumer independently checks dependency coverage, final fingerprints,
source/session, parent ancestry, transaction assembly and finalized barrier.

Each `yellowstone` chain can define up to seven `failover_sources` in preference
order. Each entry supplies `source_id`, `endpoint`, `manifest_directory`,
`allow_loopback_plaintext` and an optional `token_file`. Source IDs and network
endpoints must be distinct. The exporters use the chain's same admitted catalog
and read requests and write Bank manifests in the directory configured for their
own source. A deployment still qualifies the actual provider fault domains.

The parser retries a failing source once before advancing to the next one and
keeps using a backup while it continues to publish verified Banks. Every
subscription has a Bank progress deadline based on the larger of its
connection and idle limits. Heartbeats leave that deadline unchanged. On a
single source the fixed completion deadline takes over while a finalized
boundary is pending. When a backup is available, the earlier deadline applies.
Every retry starts a new session. The parser checks the backup's native parent
slot and blockhash against the last published Bank before using replay to close
the gap. If replay cannot establish continuity, the parser can obtain a fresh
finalized baseline and record the uncovered slots as a history gap. The stream
status reports the current `source_id` and `source_switches`. Within each
session `captured_cursor` tracks durable frames and `buffered_frames` reports
receipts waiting to enter projection. `received_bank_slot` tracks the Bank
identities encountered in ordered projection and `complete_bank_slot`
tracks assembly that passed the finalized proof barrier. `published_bank_slot`
advances after the owner commit and WAL checkpoint. `source_to_receive_ms`
and `receive_to_publish_ms` describe the most recently published Bank, measured
from its verified manifest time, first captured Bank frame and completed
checkpoint. A latency is null if the corresponding clocks are out of order.

## Finalized HTTP account batching

For a Solana chain configured with `confirmation_tag: "finalized"`, the
optional `solana_rpc_account_batch_size` bounds each `getMultipleAccounts`
request to 2–100 addresses. The default is 100. Each shard reserves one
address for Clock. The Parser qualifies the result only when all shards
have the same finalized context and Clock, and the closing block anchor
matches the initial block anchor. Each attempt stays on one RPC endpoint
and shares the existing account response and shard-count budgets.
With an explicit batch size, the Parser reads up to eight shards concurrently.
If the finalized context differs across shards, it may retry the entire read
twice within the provider deadline. Only a complete successful read becomes
the baseline record. The WAL retains raw responses already recorded during
earlier attempts.
Keep the same batch size when replaying that capture from the source WAL.

## Finalized RPC history

The history worker requests full transaction JSON with
`maxSupportedTransactionVersion: 1`. It retains the version, original response,
transaction metadata and inline v1 resource configuration. Legacy and v0
records remain supported. A full response that exceeds the advertised version
or omits the v1 configuration fails validation.

For each produced slot, the worker also fetches a signatures-only block from
the same finalized RPC. The page verifier requires the same block and parent
identity, and exact order and uniqueness of the primary transaction signatures.
An absent or conflicting list leaves the coverage cursor at the same slot.
New pages retain both raw responses under
`PUBLIC_RPC_FINALIZED_TRANSACTIONS_META_SIGNATURES_RAW_V2`. Existing V1
archives remain readable and can still anchor adjacent pages. This comparison
checks consistency between RPC responses. Bank and transaction metadata
authority still depend on the configured source.

The initial slot enumeration shares the opening head round. Its result is
held until genesis, finalized height, and the pinned header all pass. The
worker then reads the listed transactions. In the final read wave the worker
starts proving the full range's successor when an RPC permit is available. If
the reads yield a shorter prefix, it discards the full-range proof and proves
the shorter boundary. The closing head round follows collection of the range
and transaction receipts.

History fetches the full and signatures-only views for up to two slots per
page wave, with at most four concurrent RPC requests per page. These requests
share the page's decoded-response budget. Once the earlier slot has both
matching views, the later slot may continue for the longer of the earlier
slot's observed read time and one quarter of the source attempt budget,
capped by the existing block deadline. If that wait expires, the worker can
prove and commit the prefix while leaving the later slot pending. Receipts are
retained in slot order, and the queue verifies the page before the durable
write. New receipts store the exact
response bytes as Base64. Readers also accept the numeric-byte arrays stored by
older versions. The codec streams Base64 into the serialized page and decodes
each receipt directly to bytes. Transfer limits use decoded bytes and storage
quotas use the serialized page size.

`history.solana_parallel_pages` accepts 1–32 and defaults to 1. A scheduler
turn can read independently leased ranges together. The queue reserves room
for maximum-sized pages and their boundary records under the local byte and
record quotas, and saves the leases together. It uses ready disjoint jobs,
or splits tails once the queue has covered a range and learned a page width.
Completed reads verify their evidence and serialize the pages on blocking
workers within the admitted batch. The queue settles the prepared pages in
ascending slot order. At settlement it checks the original lease and shared
boundaries before extending coverage. The ceiling is four concurrent RPC
requests and one decoded page budget per admitted lease in a history
duty-cycle turn. Configurations above
three concurrent pages need a larger local byte quota to reach the limit.

The replay page limit is shared across chains in the process. A chain
reserves capacity before it leases ranges and releases it when the batch
finishes. When there are more chains than slots, chains take turns.
Each chain starts replay at its configured share of the page limit. If at
least half the claims in a replay batch, and at least two pages, reach the
source deadline or report HTTP rate limiting, the next replay limit is half
the number of claims, rounded down. Two full batches of durably committed
pages raise the limit by one, up to the configured share. The internal
status exposes this limit as `replay_parallel_pages`; `parallel_pages`
still reports the configured per-chain limit for replay and archiving.
Status also exposes `process_parallel_pages`, the shared replay ceiling,
and `available_process_pages`, the currently unreserved capacity. The
available count is sampled when status is read and can change immediately
as another chain starts or finishes a batch. An idle chain's configured
share remains its own per-batch ceiling.

Queue admission returns unused page reservations immediately. Waiting for
a reservation happens before leases are created. Stop and control changes
are checked before RPC reads, blocking page preparation and archive upload.
An archive upload uses the time left after page preparation within the
same operation deadline. Blocking preparation is awaited to completion,
so a slow storage operation can exceed that deadline before its result
is checked. Owner-lock retries stop after their bounded wait expires.

Full `getBlock` responses can use up to three quarters of the 16 MiB page
budget before Base64 encoding, subject to `journal.max_payload_bytes`. The
ordinary 4 MiB per-response cap still applies to signatures and control
requests. The aggregate decoded-response budget and the serialized page
limit are checked separately. Archive restore uses the same response limits.

The opening and closing checks each verify the genesis hash, finalized slot,
and bound block header. Within one concurrently leased batch, pages on the
same endpoint with the same genesis and bound head share a successful
opening read. The worker waits for the opening check before using the
enumeration. After collecting a page's evidence, it can join a pending
same-source closing check during a 5 ms collection window. The window
closes before the first RPC is sent. A later page starts a new closing
check even if the previous one is still in flight. Each page retains all
six head receipts and charges them to its own decoded-response budget.
Internal status counts the closing rounds avoided as
`shared_closing_head_reads`. The exact enumeration of a shortened range
and its successor lookup can overlap.
The page keeps the same receipt order for replay, and a changed bound head
or parent invalidates the page.

The first wave reads two slots to measure their size. If the remaining
decoded and stored byte estimates allow it, later waves can queue up to four
slots while still running at most four upstream requests per lease. A later
slot can use a free RPC permit while an earlier response is still in flight.
The worker retains evidence in slot order and proves the actual prefix when
it reaches an unavailable slot or a deadline.

When a stored neighboring page proves the next produced slot and its hash,
the following lease can start that slot's full and signature reads alongside
the opening metadata. The exact enumeration must still identify that slot
first. Its returned identity and parent must match the stored boundary. The
worker retains the opening, enumeration, block, successor and closing
receipts for replay in the same page format.

During collection, the worker reads the block identities from both views and
requires them to agree. During blocking verification of compact pages, the
normal JSON decoder walks the full receipt and retains the block identity,
transaction version, required metadata and ordered signatures for comparison.
Both page verification modes validate the shape of optional program logs,
return data, and compute and cost units. When the RPC includes the redundant
transaction status, it must agree with the error field. Compact verification preserves log
text in the raw receipt and checks its shape without retaining a second copy.
For a failed v0 transaction with no loaded addresses, outer instruction indices
still use the account layout declared by the signed message. CPI and balance
metadata use the accounts actually present in the execution result.
Expanded facts use the complete decoded transactions for comparison. New
pages store the identities under
`produced` and the transaction arrays and metadata in the Base64 `raw` receipt
for each slot with `transactionDetails: full`. `HistoryPage::decode`
reconstructs the arrays and accepts earlier pages with inline
`produced[].transactions`. Cold recovery verifies the full and signature
receipts and checks the adjacent block links before restoring coverage.

Set `history.solana_rpc_urls` to a map of configured Solana chain keys to
ordered HTTP RPC URL lists to give historical reads their own upstream
endpoints. Chains without an override use their configured `rpc_urls`.
The history and online clients use separate connection pools. The effective
history list supplies both backfill reads and the source checks for archive
restore. Its first endpoint anchors the history dataset fingerprint.

The history worker retries the
entire page from its original cursor on another endpoint after an unavailable
RPC result, HTTP failure, rate limit, stale finalized head, or provider timeout.
Attempts share one read deadline and decoded-response budget. A successful
page contains evidence from one endpoint, checks the same bound head, and
records `rpc_source_fingerprint` separately from the dataset fingerprint.
Genesis, canonical link, and signature conflicts reject the page. The dataset
keeps its original primary-endpoint fingerprint. Within that dataset, the
last endpoint to commit a page is preferred after restart if still configured.
Status exposes its fingerprint as `last_rpc_source_fingerprint`.

With multiple leased pages, initial attempts favor ready URLs with the fewest
assigned pages. The retained source breaks a tie. A source deferred for the
first unread slot is used after the other ready URLs.
Each page can still retry on another endpoint within its own deadline and
decoded-response budget. The later result still commits after the earlier
attempt settles, with adjacent finalized block links checked at commit.
When the earliest remaining range starts backoff after its first source
deadline in parallel mode, the queue reserves its next batch for that range.
The retry still waits for its due time. A second consecutive failure returns
the range to ordinary scheduling, so later ranges can advance during backoff.

Set `history.solana_rpc_read_timeout_ms` to 1–15000 ms to give each page and
its source fallbacks a separate total deadline. The default inherits
`journal.request_timeout_ms`, capped at 5000 ms for history. The override
leaves the online RPC and archive deadlines in place. History status reports
the effective page deadline as `rpc_read_timeout_ms`.

When a history endpoint returns HTTP 429 or 503 with a valid `Retry-After`,
the worker defers requests to that URL until the specified delay or date.
The cooldown is shared across chains using the same configured history URL
in this Parser process. After an endpoint fails, the worker looks again at
untried endpoints. One that became ready during the failed read can finish
the same claim with the remaining deadline and byte budget. When every
endpoint is cooling down, the worker leaves jobs available for a later claim
and can continue offloading existing pages.

Retries prompted by this header keep the range, page width and transport
failure count. The queue applies its minimum retry interval and the endpoint
still enforces the full cooldown. Status reports `HISTORY_HTTP_RETRY_AFTER`
when the claim has to be retried.

After an unavailable history range or an empty enumeration that conflicts
with its successor link, the worker can query `getFirstAvailableBlock` within
the same read budget. The probe checks the bound finalized head and requires a
readable finalized header at the reported slot. The queue defers the older
range with `HISTORY_SOURCE_RETENTION` and makes the suffix eligible at that
slot. It keeps the old cursor available for later retries and commits coverage
only after ordinary page verification. A queue at capacity retains the full
range. [Solana RPC reference](https://solana.com/developers/docs/rpc/http/getfirstavailableblock)

An ordinary finalized HTTP refresh with a checked previous anchor can advance
the online generation while an existing history page continues under its
admitted finalized head and lease. The refresh queues any new uncovered
interval. An advancing RPC response must identify a valid parent slot before
it can qualify. Owner restart, source session changes, scope revocation, and
canonical or dataset changes still invalidate stale claims. A HEAD_FIRST
replacement with an unresolved gap also starts a new history epoch.

The queue coalesces contiguous ranges that have never been claimed. The
combined interval uses the latest admitted finalized head. An attempt that
has already been issued retains its range, head, cursor, and retry state.
A stalled worker therefore does not need one pending job for each online
refresh. The queue continues to report unadmitted ranges through its
existing tail watermark when the job budget is genuinely exhausted.

New pages verify the link to the first finalized block after the page, even
when the page ends at a produced slot. The bound head supplies the evidence
when its parent is within or before the page. Otherwise the worker retains
`getBlocksWithLimit` and the successor header and validates the parent's slot
and hash against the last produced block in the page. For an empty page, the
successor's parent must precede the page. A conflicting link leaves the cursor
at the same slot. For a complete page the worker overlaps the lookup with a
header request for the adjacent slot. If the lookup names a later slot, the
worker discards the adjacent result and reads the actual successor. Both
requests count against the page's source deadline and byte budget.
Previously stored pages remain readable.

Adjacent pages record the block identities on both sides of their shared
boundary. The queue compares them under the owner lock before extending
coverage, regardless of which page arrives first. A skipped-slot page records
the same predecessor and successor at both ends. The page, new boundary
records, and updated cursor commit in the same RocksDB batch. If an adjacent
archive predates the boundary records, the queue compares the identities that
the archived block headers actually supply. Some older dense pages retain only
the preceding block at their right edge. Boundary records count toward the
history storage budget.

Before a block wave that could yield a partial page, the worker reserves
time for rechecking the range and head. The reserve is the greater of twice
the observed opening metadata time and one tenth of the provider attempt.
If a slot read reaches the cutoff, fails with a transport or HTTP error, or
returns a JSON-RPC error or null result with the expected reply identity, the
worker can retain the contiguous leading produced slots with both responses
complete. The earlier read continues when the later slot fails. The worker
discards evidence after the first incomplete slot. If the first slot fails
before any complete block is available, the next configured source retries the
original range within the shared deadline and byte budget. An invalid reply
identity or inconsistent block identities fail page verification. After a
complete wave, the worker estimates the next wave using the largest observed
block and longest observed wave.
It issues a single-slot wave when the remaining byte budget can fit one
observed block plus the closing metadata. If the next read and closing
metadata are unlikely to fit the page budget or source deadline, it can
finish a prefix of the original claim.

When a read stops at a slot that could not be fetched, a successful prefix
commit also records the source to defer for that job's next slot. The next
claim tries available alternatives first and can still return to that source
within its normal deadline and byte budget. The hint is written atomically
with the prefix cursor when it fits the queue metadata budget and cleared
once the slot is covered. Each claim independently acquires and verifies all
RPC evidence at its selected endpoint.
Shortening for local byte capacity or estimated time headroom leaves the
source order unchanged.

Each RPC attempt reserves one eighth of its remaining transfer budget, up to
32 KiB, for metadata. Full block and signature responses cannot consume the
reserve. If a later transaction view exceeds its response cap or the body
budget, the worker can close and commit the contiguous prefix it already read.
The prefix still needs its exact enumeration, successor, and closing head.

When the exact listing contains one produced slot, the worker reads the
claim's successor evidence alongside that block's transaction and signature
views. Both reads share the page's source deadline and response budget.
The worker rechecks the finalized head after both reads finish and stores
the block and successor evidence ahead of the closing receipts.

The worker also checks the stored size of a completed wave. It retains
consecutive leading blocks that fit and compares the assembled page's exact
JSON and Base64 size to the storage budget. If the closing receipts or JSON
fields push the page over the limit, it removes a trailing block and proves
the shortened boundary again. The queue still verifies the serialized size
before writing. A first block that cannot fit leaves the cursor in place.

The worker reads the prefix's exact slot listing, successor lookup and
successor header in parallel. It uses the original listing to request the
header and requires the fresh lookup to identify the same slot. The closing
head check follows these reads. All requests stay within the original time
and byte budgets. The worker reuses the full block and signature responses
already fetched and can commit the prefix even when the original range's
far boundary is unavailable. The queue advances through the verified prefix
and uses its width for subsequent work.

When a page fails with a response or storage budget error, a source deadline,
or HTTP 429 without a valid `Retry-After`, the queue retries the same
starting slot with half the failed width, down to one slot. The queue retains
that width across restarts and uses it for fresh claims in the same dataset.
After a full-width success that uses at most half the source deadline, the
worker estimates the cost of adding another slot from the retained full
and signature receipts and the encoded block header. It can widen by one
slot if the largest observed slot fits both the decoded response and stored
page budgets, up to the configured maximum. An empty page uses one third of
each byte budget as the widening threshold. Retry delays count consecutive
failures since the last committed page. The lease continues to bind each
individual attempt. A failed attempt leaves the coverage cursor at its
existing slot, including a single
oversized slot. The same finalized head and global history quotas apply to
all page widths. Stored transaction evidence carries
`historical_accounts_complete: false`.

The Solana parser accepts optional `history.solana_archive_max_bytes` and
`history.solana_archive_max_pages` limits for its local history evidence.
The defaults are 64 MiB and 4,096 pages. The supported ceilings are 4 GiB
and 65,536 pages. A page that would exceed the remaining byte quota retries
at a smaller width from the same slot. The source's learned width applies
independently of this storage retry. When even one slot cannot fit or the
page count is exhausted, the queue reports `QUOTA_PAUSED` and preserves the
stored pages and cursor. Restarting with a larger applicable quota allows
the queue to resume. Online readiness remains independent of the archive.

Set `history.solana_archive_offload: true` alongside `history.enabled` and
`journal.checkpoint_store` to offload committed history pages. The worker
uses the configured conditional-write object service and the bearer token
for its exact base URL in `journal.source_auth_tokens`, when configured.
Each original page and its manifest are written beneath
`solana-history/v1/<page-sha256>/` and read back before RocksDB removes the
local page. Uploading an archive reuses the local page buffer. Immutable
objects are compared against the original bytes as the readback arrives,
with the exact original length as the read bound. The receipt, needed
boundary records, and quota accounting
commit in one RocksDB batch. Upload failures leave the local evidence available,
and retrying across a restart reuses identical remote objects.

A scheduler turn selects up to `history.solana_parallel_pages` durable pages
for offload and checks local capacity. The worker can prepare and upload the
selected pages concurrently and settles them in slot order. When a replay
batch has several leases, it can hand recently committed pages to the
archiver within the same turn. This reuses the serialized bytes from the
durable write and the boundary evidence from its validated owner commit.
The archiver derives the content address from those committed bytes. For
pages found by scanning RocksDB, it reads the stored page and extracts the
boundary evidence before uploading.
Initial archive candidates get priority, and the turn limits
the total attempts for both existing and newly committed pages together.
Newly committed pages can enter the bounded upload stream as they arrive.
The worker processes verified receipts and local reclamation in page order,
even when a later upload finishes first.
The next scan picks up durable pages beyond this allowance or after a failed
handoff. Single-page replay turns leave the new page for the next turn's
overlapping archive work.
A failed attempt leaves its local page recoverable for retry. Each page
leaves RocksDB only after its two remote objects pass readback verification
and its receipt commits locally.

An owner mutex conflict during archive selection or receipt commit is
retried at the history polling interval within the journal request timeout
(capped at five seconds). A commit retry holds the already verified receipt
and does its local checks again. Pausing or stopping cancels pending retries.
If the owner remains busy through the deadline, the next archive turn can
recover the page from RocksDB.

Archive preparation and upload can also overlap the next replay. This
requires room for a full page and its boundary records under the local count
and byte limits. With less room, the worker tries to claim after each durable
archive receipt in the initial archive batch. The queue checks the reclaimed
capacity against the live limits before admitting a replay batch. The default
history duty cycle charges the turn's elapsed wall time.

Set `history.solana_dedicated_rpc_pacing: true` to use work-based pacing with
dedicated replay RPCs. Every configured chain must supply explicit
`history.solana_rpc_urls`, with hostnames distinct from every online RPC and
Yellowstone host. Deploy the history sources with a separate upstream resource
budget. The history worker charges active replay polls, work on the blocking
page verification workers, elapsed local queue operations, and time covered by
active archive uploads or receipt commits to `history.max_worker_share`.
Overlapping archive operations are charged once. Gaps waiting for a new page
to commit use the replay work's existing accounting.
Time spent awaiting replay RPCs already contributes to the interval required
by the charged work. The next batch waits only for the remaining interval.
Decoded byte and page limits, request concurrency, timeouts, and Retry-After
continue to apply. History status exposes `last_work_ms`,
`last_turn_elapsed_ms`, and `cooldown_ms` for this calculation.

Each configured chain schedules its replay and archive turns independently.
The runtime divides `history.max_worker_share` equally among the chains.
It divides the page concurrency budget among the workers in chain-key order,
with at least one page per chain. The total is the larger of the configured
page limit and the chain count. The status endpoint reports the chain's
`chain_worker_share`, effective `parallel_pages`, and last turn metrics.
Pausing history cancels work for that chain. Workers using the same RPC URL
observe the same Retry-After cooldown.

The history status reports total, local, and archived page counts, along
with the dataset hash and any archive error. A local quota counts retained
pages and the bytes of retained history evidence, including receipts and
boundaries. The authenticated endpoint
`/internal/chains/{chain}/history-archive/{dataset}/{revision}/{from}/{to}`
returns the receipt for an exact archived range. Use the supplied page and
manifest SHA-256 digests to check the downloaded objects. The worker retains
coverage and boundary checks across locally retained and offloaded pages.

To rebuild a lost local history index, start an owner with the same history
dataset and object store, publish its current finalized baseline, and pause
history through `POST /internal/chains/{chain}/history-status`. With the
configured API bearer token, send `POST /internal/chains/{chain}/history-restore`
with `{"pages":[{"page_sha256":"…","manifest_sha256":"…"}]}`. Supply the pins
from a retained receipt or a verified object inventory. Each request accepts
up to eight pages and 64 MiB of original page data from one canonical revision.

The owner verifies all pinned manifest digests and the aggregate declared
page size before downloading payloads. Manifest reads and payload reads
each run with up to four concurrent requests. Every page has an exact
manifest byte bound and SHA-256 check. The owner replays the stored RPC
evidence, then checks archived heads, terminal slot links and each produced
block's ordered primary signatures against configured finalized RPC sources.
The owner opens and closes each source's read at the same current finalized
anchor. A backup can check missing slots within the original deadline once
the preceding source's checks are closed. Up to four slot reads run at a
time. Any observed conflict rejects the import.

Receipts, boundaries, coverage and the first restore's evidence commit
together. Read evidence for a restored range by appending
`/restore-evidence` to the authenticated archive receipt endpoint. It includes
the finalized anchor, source fingerprints, RPC response digests and ordered
signature digests. Evidence counts toward the retained history byte quota.
Repeating the import preserves the original evidence. When history resumes,
the queue fills gaps through the current finalized head and skips recovered
coverage. Online readiness continues to come from the live baseline.

## Committed history gap declarations

`GET /internal/chains/{chain}/history-gaps?limit=16` returns exact gap
declarations recorded on this owner disk. Use the Parser bearer token. The
response pins the ledger with `pin.ordinal` and `pin.sha256` and returns the
page as `records`. For the next page, pass `next_after` as `after` and the
same pin as `through` and `sha256`. A null `next_after` ends the pinned read.
The pin stays valid after new records are appended or the same disk reopens.
`pending` indicates that some committed declarations still await indexing.
A pinned read covers the indexed prefix even while further inputs are pending.

The owner persists exact inputs with the baseline and builds the read index in
bounded batches. Each record includes the first locally recorded declaration in
its ownership and scope, the committed snapshot reference, and the Kafka topic
and cursor recorded by the owner. The endpoint exposes local committed evidence.
For a snapshot with `history_gap_archive`, `history_gaps` contains the exact
declarations carried inline. The rest are disclosed through the fixed ledger
prefix referenced by `history_gap_archive.through` and `history_gap_archive.sha256`.
Router quotes return this same reference as `quality.historyGapArchive`.

To archive a pin, save the complete JSON from each of its pages in one directory.
Name each file `page-{last_record_ordinal:020}.json`. Keep the pages in storage
that survives loss of the owner disk, and record the fixed ordinal and SHA-256
in the operator's trusted release or recovery records. Upgrade the Parser and
its Router consumers to the release that recognizes `history_gap_archive` before
sealing a prefix. To make this prefix
available for compaction, stop the Parser and verify the retained pages against
the existing owner database:

```sh
source-evidence-rust --seal-history-gap-archive --config config.yaml \
  --chain solana:mainnet-beta --archive gap-pages --through "$through" --sha256 "$sha256"
```

Sealing advances only after the entire archive matches the exact local ledger.
An empty Parser can recover its current scope when the retained Kafka tail
under the active owner assignment already carries a committed archive pin.
The owner retains the same pin and queues new exact gap declarations from
committed snapshots. Until the prefix becomes readable, the unpinned ledger
endpoint reports `pending: true` and a request for the fixed prefix returns a
pending error. Current state can advance while history remains pending.

To complete that prefix while the Parser stays online, POST the raw page JSON
to the same authenticated `/internal/chains/{chain}/history-gaps` endpoint.
Send the final page first. The result's `next_through.ordinal` identifies the
last record of the next file to send. A null value means the prefix is complete.
The endpoint accepts only the prefix already recognized from Kafka or existing
pages for an idempotent retry. Each request is capped at 8 MiB and the
configured API body limit. Export narrower pages if the API limit is lower.

For offline recovery, stop the target Parser and run this command against its
waiting owner database or an empty owner database:

```sh
source-evidence-rust --restore-history-gap-archive --config config.yaml \
  --chain solana:mainnet-beta --archive gap-pages --through "$through" --sha256 "$sha256"
```

The offline tool verifies pages in reverse order against that fixed digest. It
persists verified pages as it goes, so supplying a missing page and retrying
with the same pin resumes the restore. The owner can read the ledger after the
first page in the original order has also been verified. For a waiting owner,
the prefix must match the pin that it recorded from Kafka. Once it is installed,
the normal indexer appends queued declarations and deduplicates against the
restored records. For an import into a completely empty database, the normal
owner verifies that the retained Kafka tail covers the last restored
declaration's reference and cursor before continuing the ledger.

## Same owner RocksDB transaction

`owner_scope::OwnerScopeStore` implements `ProductionTransactions` on the existing
Store; normal service does not publish through FileScopeStore.

- Admission persists deduplication, aggregate job/account reservations and identity.
- Claim persists attempt/session/deadline. Checkpoints use exact attempt/fence CAS
  and legal phase transitions. A reclaimed attempt restarts complete restoration.
- Prepare writes the verified publication/attempt and the exact owner Unit into
  the SAME WriteBatch as online/prepared. Prepared is never READY.
- After Kafka commit, the SAME owner apply WriteBatch writes snapshot, local
  journal, broker cursor, demand queue changes, READY ledger and commit proof,
  and removes prepared. Embedded development uses its actual local owner journal
  cursor through that same path; it does not pretend to have a Kafka transaction.
- PostgreSQL authority checks read the real registry/lease namespace, including
  owner, assignment, generation and canonical fence. READY additionally checks the
  committed journal sequence so an externally committed revocation fences old
  bootstrap state. Embedded authority checks read
  the durable current owner-session/fence row under the exclusive RocksDB handle.
  A cached renewal deadline is not sufficient authority.
- Freshness is rechecked after final I/O, including ProductionStore reads and
  bootstrap serialization. A READY read must match the committed reference,
  current authority, exact job attempt and original bank timestamp. After the
  final authority I/O, phase LIVE, receipt session, WAL generation, catalog and
  current owner reference are revalidated through a synchronous local read barrier.
- Any ambiguous write/publish result seals the owner. Reopen retires the prior
  owner session; the exact prepared outcome is reconciled against the journal
  before allocating another generation. Reconciled historical data alone is not
  live READY. A failed attempt cannot erase a possibly committed prepared intent.

`service_scope_runtime::publish_scope_unit` bridges synchronous ScopeController
publication to the owned asynchronous operation. The blocking worker sends one
publish request; the chain actor services it and remains held until commit or
bounded reconciliation outcome. HTTP cancellation cannot drop an in-flight
publication. Graceful close drains that actor before releasing writers. The current Parser
uses its shared recovery actor, so slow publication can serialize other configured
chains; per-chain parallel publication is not a property of this implementation.

## Scope selection and tail

The current admitted catalog is read dynamically. Startup restores the configured
initial pool subset (or the first admitted pool when none is selected). A request
can expand that subset from an immutable certified bank cache. Unknown/unavailable
scope is durably coalesced and admitted on a current bank, never by importing old
numeric state. The publication is a complete baseline for the selected scope.
The native request and required proof/recovery boundary use that actual target
before assembly; unrequested catalog dependencies do not gate readiness. The
full catalog identity/revision still binds every request and manifest. Full-block
transport may include unrelated accounts. V2 independently enumerates native
writes, so the consumer selects target keys and derives their exact write count,
including repeated writes. Legacy V1 has only an aggregate count: when it supplies
a larger explicitly complete scope, assembly retains that entire declared proof
rather than inventing a smaller count. No dependency is required merely because
it belongs to another admitted pool. A requested expansion absent from the
certified bank stays pending and starts a fresh receipt/native request session;
it cannot become READY from a smaller cached proof.

ManifestRecoverySource supports a real nonzero bank tail when the previous
certified bank is the actual parent, source/session and WAL generation match,
raw receipt and source-sequence deltas agree, and the entire scope is present.
It restores baseline shards, verifies those bytes, and returns the independently
certified final scope. Events count the exact receipt-cursor interval; tail bytes
use a conservative per-frame cap. Session changes, unknown ancestry or exceeded
budgets select a current-bank HEAD_FIRST baseline. There is no cross-session
write_version comparison. Initial and reconnect history gaps remain explicit and
never gate current scope readiness.

Yellowstone transport replay checks the first manifest's parent slot, block
hash and complete account state against the last committed owner receipt. Its
state digest omits source-local write versions and Bank IDs. For an automatic
scope change under the same operator catalog, the Parser reconstructs the old
committed account scope and verifies the contents of all accounts shared with
the new scope at the same canonical parent. It checks each source's native write
versions within its own session. An older receipt without usable native evidence
can establish a HEAD_FIRST baseline. Conflicting contents for a provable shared
parent are rejected, including during HEAD_FIRST.

When the approved operator catalog is unchanged, the normal owner can start a
second Yellowstone session for an expanded or moved scope. The existing
session stays authoritative for the unchanged pools while the candidate checks
its first Bank within the configured replay and stream budgets. No candidate
frame enters the official WAL until the old session is at a complete Bank and
the candidate still identifies the exact current owner parent. The normal
owner then captures the candidate's original frames and repeats validation
before changing the published scope. If the old session advances first, the
candidate can retry from its newer parent. Actual source failure, conflicting
finality, lease loss and missing old Bank proof still use the regular readiness
and revocation gates.

## WAL checkpoint and whole-segment retention

Only `Store::committed_wal` can mint the normal committed capability from the
actual same-batch owner proof and provenance. The capture worker checks chain,
source/session, WAL generation, cursor and record digest before checkpointing.
The owner batch also saves a durable receipt for restart. The Parser can use
it to advance a stale WAL checkpoint after verifying the original frame.
Archive recovery accepts that receipt after scope revocation without granting
online scope authority.
A segment rotates from a verified owner checkpoint. If capture hits capacity
between committed Banks, the segment manifest binds the later raw frames by
their terminal sequence and digest. Offline audit verifies the entire frame
chain and assembles Banks only through the owner checkpoint. The single capture
writer closes before the segment is verified and atomically renamed into an
archive. The parser saves a digest-bound copy of each native manifest in
`CAPTURED_MANIFESTS` before preparing an owner Unit. On restart it reconciles any
prepared Unit before pruning those copies. Sealing verifies the WAL session,
manifest identity and digest, syncs the archive copy, then removes the staging
copy. A pending seal can resume from files already transferred to `NATIVE_MANIFESTS`.
Each new segment starts fresh source sessions, and the parser establishes live
authority through a new owner publication.
The transaction projector checks the notification signature against the first
signature in the nested signed transaction. It retains the original transaction
and status bytes. Selected Bank evidence includes the parsed failure flag, fee
in lamports, compute units when present, and counts of outer and inner
instructions. The projector validates instruction account indexes against
the static and address-table account footprint.
Each session's first owner commit preserves its admitted catalog by digest in
`NATIVE_CATALOGS`. The offline auditor uses the digest referenced by that
session's manifest records, including when one sealed segment spans multiple
catalog revisions. Legacy segments continue to use the configured catalog.
Archived evidence binds the source from the sealed receipt, captured WAL and
Bank manifest, so a retired source remains auditable after removal from the
live configuration. Segment scans check that each session occupies one
contiguous run with a fixed source and WAL generation and consecutive frame
ordinals, including raw-only segments and uncommitted tails.

Current snapshot, prepared Unit, admitted/running jobs and unresolved publication
intents protect sessions from eviction. Terminal job/commit audit metadata alone
cannot resume recovery and does not retain old WAL sessions forever; current
committed state remains independently protected by its snapshot reference. Segments containing protected sessions
are never removed to make a quota pass. Optional archive_retention supplies independent max_segments/max_bytes caps.
When absent, archive count uses max_stream_slots and total archive physical
file bytes use max_wal_bytes. Native sidecars count toward that physical budget.
A protected-capacity conflict fails closed. Rotation also uses a conservative
combined raw/native byte threshold and a completed-bank-count threshold.
Restart retries an interrupted seal in the active WAL before subscribing again.
If the active WAL directory is absent and the owner still holds native manifest
references, the owner atomically transfers those references and their committed
receipt to a bounded history registry. The parser can resume HEAD_FIRST capture
while a separate worker checks the archived receipt, reopens the sealed WAL
read-only, and verifies its frame chain, session inventory, checkpoint and
uncommitted tail. The worker releases the references after verifying the exact
Bank manifest inventory, digests and referenced catalogs. Failed verification
retains the references for retry and is exposed through
`archive_handoffs_pending` and `archive_handoff_last_error` in stream status.
Pending segments remain protected from eviction and count toward archive quotas.
If older segment metadata becomes unreadable, rotation keeps the segment,
charges its physical size and logs the retained count. Rotation can proceed
while the remaining quota covers the new segment.
The registry uses the configured archive segment count and a separate allocation
equal to the owner metadata byte budget.
If the active WAL reaches capacity before its first Bank
commit, the parser seals the durable raw frames with `FRAME_ONLY_SEGMENT.json`
and opens a fresh source session. Raw-only segments share the same retention
limits and session protections. The parser resumes from the last published
Bank when replay is available, or acquires a fresh head and records the
unproven history interval.
Owner ledger retention derives from max_catalog_pools and max_wal_records;
account/snapshot budgets derive from max_stream_bytes. These are explicit caps,
not RSS or throughput measurements. RocksDB physical amplification remains an
operator disk-quota concern for the active database.

For a single receiver, the authenticated source-refs endpoint returns a coherent
union of owner DB and ingress staging references. Shared exchanges use the
[two-peer reference bridge](../../deploy/solana/README.md) and per-session locks
on the exchange volume. Readers pin their session before publishing its request
and keep the pin through detached manifest reads. The exporter takes exclusive
locks for reclaimable session stripes before the reference read and holds them
through removal and directory sync. The two Parser peers report their local
references, and the bridge uses the current writer's verified native committed
reference as the watermark. GC only removes unprotected manifests outside the
exporter's bank window at or below that watermark. If either peer is unavailable
or the response declines permission, the exporter keeps files and continues
current export and retained replay within the same directory budget. A reference read
uses one 100 ms monotonic deadline across connect, request writes and response
reads. Slow fragments use the remaining time, and a late response grants no
reclamation authority. The optional local regular token file is read
synchronously before connecting; its elapsed time counts toward the deadline.
The native freeze performs scope admission once. If admission already reclaimed
files, export uses the resulting inventory and skips a second reference read.
Both export paths charge
new manifests against `max_sessions * (max_banks + 8)` using the directory
inventory, including unrelated and temporary entries. The exporter reserves one
entry per configured session for receiver control writes and refreshes the
count near capacity. If only one manifest fits, it serves the receiver's
oldest missing eligible transition first. At capacity, the exporter keeps the
verified Bank in its bounded memory window and reports
`NATIVE_SOURCE_DIRECTORY_BUDGET` for pending manifests. A later freeze can
replay those Banks once capacity is available and both endpoints of the
transition remain in the window. When an existing directory exceeds the limit,
scope admission attempts one bounded collection and retries the inventory only
after eligible files have been reclaimed. With no refs endpoint, capacity can
be restored by the operator's authorized retention workflow.

### Offline verification of a sealed segment

Use `--verify-segment` against a closed, immutable archive with the original
source configuration. Committed Bank archives also require the captured pool
scope and admitted catalog revision. Supply the manifest checksum from a
trusted record kept separately from the archive.

```sh
source-evidence-rust --verify-segment --config parser.yaml --chain solana:mainnet \
  --segment /path/to/archived-segment --checksum "$TRUSTED_SEGMENT_SHA256"
```

The command opens RocksDB read-only and verifies the raw frame hash chain,
recovery cursor and source sessions. For `FRAME_ONLY_SEGMENT.json` it reports
the verified frame count, last cursor and source sessions as raw capture evidence.
For `OWNER_SEGMENT.json` it also checks the native manifest inventory, projects the
recorded Yellowstone frames and runs the normal Bank assembler in replay mode,
using the archived parent account and write proofs within each source session
and WAL generation. The last reconstructed Bank must match the sealed owner
receipt, including the cursor and its record digest. The report includes each
replayed Bank's anchors and manifest digest and counts raw frames outside
assembled ranges, including the tail of an abandoned session. A Bank with
missing evidence inside an assembled range fails verification. A sealed scope
transition binds its receipt to the first native Bank in the new session, even
if that Bank preceded publication. Its segment retains the previous native
manifest and effective catalog in `SCOPE_TRANSITIONS`, within the segment byte
budget. The auditor independently projects the old account scope, verifies
its native versions, and compares shared accounts with the new session's
canonical parent. A missing or altered dependency fails verification. A
verified receipt appears as `scope_transition` on the corresponding Bank in
the segment report. The audit needs only that sealed segment and its pinned
checksum even after an older segment is evicted.
One segment can contain validated Banks from different configured sources.
Sealing binds each saved manifest to the source recorded in its WAL session.
Segments created before local capture can still require the manifest files in
the original source directory. Keep the recorded source IDs in the configuration
used for offline replay.

The selected Bank report includes the decoded transaction `error` beside the
raw metadata checksum. When finalized RPC transaction metadata is witnessed,
each `meta.err` must match the archived error, including the failing instruction
and error code. Re-export an older report from its original segment to include
this field. Signature-only verification can still read older reports.

This command produces historical evidence without opening a transport,
publishing state or granting online readiness.

Add `--bank SLOT --blockhash HASH` to extract one exact Bank after the entire
segment passes verification. The offline report includes the ordinary decoded
pool states for the scope recorded at publication, versioned account data and fingerprints,
and primary transaction signatures in execution order. Account data uses the
same base64 representation as the ordinary decoder. The digest binds these
values to the trusted segment checksum and catalog. The output omits online
writer and publication state.

The integration command `r01_public_catalog_solana_bank.py verify-native-archive`
can invoke that replay and cross-check the recovered chain genesis, block header,
and ordered signatures with a configured finalized RPC witness.

Supply `--router-replay /path/to/xone-historical-solana-quote`,
`--router-config router.yaml`, and `--quote-requests requests.json` together
to include Router amount estimates in the verification artifact. Build the
replay binary with `cargo build --locked -p xone-quote-api --bin xone-historical-solana-quote`
from `dex-router`. The requests file is a JSON array of up to 16 ordinary
fundless `FAST` requests for the archived chain. Each `EXACT_IN` request supplies
`sellAmount`. Each `EXACT_OUT` request supplies `buyAmount` and `maxSellAmount`.
Include `chainKey`, `sellToken`, `buyToken`, `slippageBps`, `verification`, and
`kind` in both forms. The replay uses the Router configuration's search and
split limits. The artifact records the archive, Bank, request, and routing
policy digests and contains indicative estimates scoped to the archived block.
The estimate-only binary omits state policy, transaction execution, and online
quote identifiers.

Add `--native-single-pool` to the integration command to compare each eligible
single-swap estimate with the original program in the pinned local LiteSVM
runtime. The tool rehashes the archived account writes, verifies the program
deployment and classic SPL Token image, and uses the archived Clock. The
negative control changes the slippage limit by one token base unit at the
quoted amount. The successful case checks input debit, vault changes and
recipient credit against the estimate. This comparison supports classic SPL
Raydium CPMM with creator-fee state, Raydium CLMM and Orca Whirlpools. It uses
synthetic local funding and the pinned runtime feature set.

Use `--native-route` to compare ordered multi-hop or split allocations in a
single local transaction. The historical Router reuses its normal preparation
code for the selected paths, including the Whirlpool vault-to-vault two-hop
instruction. Each run starts from the verified Bank accounts and uses local
payer, recipient and intermediate token accounts. It checks the aggregate
source debit and recipient credit, intermediate balances, vault deltas and
Token-2022 withheld amounts. The normal atomic leg and packet limits apply.
The resulting fees and signature belong to the local replay.

For new archives, set `"capture_execution_accounts": true` in the admitted
Yellowstone catalog before collecting the segment. This includes the Raydium
CPMM creator observation PDA and the additional program accounts needed for
CLMM and Orca execution. To capture the CPMM observation for a specific legacy
or creator pool, set `raydium_cpmm.capture_observation` to `true` in that pool's
catalog entry. The settings are part of the catalog digest and affect source
registration and the Bank proof. Replay requires the catalog used at capture.
Use `constraints.maxHops = 1` and a single-eligible-pool
request scope for the native comparison.

`capture-native-archive` starts an isolated normal Parser and waits for a
sealed WAL segment. It reads the pinned native Bank from the running Parser
before stopping it, then verifies the Bank through the finalized RPC witness
and the native route comparison. Supply one `yellowstone` source as `--source`.
Its `catalog_file`, `manifest_directory` and optional `token_file` paths are
relative to that file. The source's same-node Bank exporter must be running and
able to see registrations in the configured manifest directory. The witness
is an independently configured finalized HTTP RPC.

Supply `--live-router /path/to/dex-router` to also require the normal Router
to serve the supplied ExactIn and ExactOut requests at two increasing Parser
published Bank references before ending capture. The live observations are
saved in `live-router-quotes.json`. Capture selects a Bank whose slot, blockhash
and pool scope match one of those observations. After the independent RPC witness, the replay
compares wallet-free live and historical amounts using the live Router's
configuration, then checks the archived transaction on that same Bank.
Use `verify-native-archive --live-quotes live-router-quotes.json
--live-router-config live-router/config-test.yaml` with the recorded segment,
slot, blockhash and quote replay arguments to repeat the comparison.
`--witness-transaction-metadata` requests a bounded full finalized block from
the witness RPC and compares status, fees, compute units, cost units, instruction counts,
and a digest of the transaction message and ordered instructions for every
archived transaction. The digest includes the message version, recorded CPI
stack heights, ordered native and token balances before and after execution,
program logs, and optional return data.
Token balances use raw integer amounts and decimals. The launch-chain batch
enables this comparison for legacy, v0 and v1 transactions. The v1 digest also
binds each optional inline transaction budget field.
If the retained Yellowstone block includes a block height, the witness must
report the same height. The slot remains the key for selecting the Bank.
The Yellowstone parser checks that outer instructions reference static program
accounts, CPI groups follow their outer instruction order, and CPI account
indices refer to accounts actually loaded for execution.

```sh
python3 integration/tools/acceptance/r01_public_catalog_solana_bank.py capture-native-archive \
  --parser /path/to/chain-parser-rust \
  --source /path/to/yellowstone-source.json --witness-endpoint "$FINALIZED_WITNESS_RPC" \
  --router-replay /path/to/xone-historical-solana-quote --router-config /path/to/router.yaml \
  --quote-requests /path/to/requests.json --output /path/to/new-native-run --timeout 180
```

The new output directory contains the isolated owner state, frozen catalog and
requests, and Parser log. `owner-bank.json` contains the pinned report and
`capture.json` records its digest before the RPC witness and runtime comparison.
`replay-native-capture` verifies that digest before reusing the report, including
after the WAL segment is evicted. It uses the offline auditor for older captures
without a saved owner report. Supply `--auditor` to capture if you also want to
compare the online result with an offline audit of the same segment.
`evidence.json` is published after the witness and native route comparisons
succeed. Each result covers the actual paths selected for the supplied requests.

With `--live-router`, capture waits for two published Banks linked by parent
hash and consecutive journal sequences in one owner generation. It saves both
owner reports and the digest of the live quote batch. Each Bank gets its own
finalized RPC witness, archived quote comparison and native route replay. The
predecessor report is stored as `owner-bank-predecessor.json` and its replay
evidence appears under `consecutive_predecessor`. Each Bank contributes its own
coverage rows to the launch window report.

For two Banks retained in the same segment, the capture reads both through
`GET /internal/chains/{chain}/history-native-bank-pair/{segment}/{checksum}/{first_slot}/{first_hash}/{second_slot}/{second_hash}`.
The authenticated request verifies the segment once and returns two ordinary
Bank reports in parent-first order. For Banks in different segments, capture uses
`GET /internal/chains/{chain}/history-native-bank-pair/{first_segment}/{first_checksum}/{first_slot}/{first_hash}/{second_segment}/{second_checksum}/{second_slot}/{second_hash}`.
The Parser verifies both pinned segments under the same request deadline. Pair
reads check the parent slot and hash, pool scope, adapter set, and the child
manifest's complete parent account bytes against the preceding Bank. Native
write versions remain scoped to their source sessions. Each report has a 32 MiB
budget.

Parser-only capture and replay also run the offline auditor on the two pinned
Banks. The auditor repeats the complete parent account comparison and returns
the same two reports as the authenticated owner endpoint. `evidence.json`
records `parent_account_state_verified` after the audited reports match the
owner reports. `--offline-witness` rechecks the retained finalized HTTP
responses, and `--expected-scope-pools` optionally checks an independent list
of exact pool IDs.

Each new parser-only Bank pin records the configured source ID and endpoint
SHA-256 used for that publication. A configured failover may supply either Bank
if the owner publication, sealed archive and offline audit agree on that source.
The independent finalized RPC must be separate from every configured source.
Older captures without per-Bank source pins can still replay primary-source
publications.

Strict launch replay requires a normal PostgreSQL/Kafka owner. The default
`http-development` capture can still be collected and replayed as local owner
evidence. Its `local-owner/` cursor does not prove Kafka publication.

For a candidate capture, supply the independently pinned build manifest and
`--owner-transport-config /path/to/owner-transport.json --owner-transport-config-sha256 SHA`.
The profile uses `version: 1`, `scope: SOLANA_PARSER_KAFKA_CAPTURE_TRANSPORT`,
`chain_key`, `owner_assignment_version`, `approved_topic`, `journal`, `control`,
`api_tls`, and `client_tls`. Set `journal.transport` to `kafka` and provide the
normal `journal.kafka` fields with SSL, one topic map entry matching the
approved chain and topic, and an approved writer identity. Use the normal
PostgreSQL `control` fields with `allow_plaintext_development: false` and the
registry's approved assignment version. Both TLS objects use `ca_file`,
`cert_file`, and `key_file`. The capture client's trust must validate the
server certificate for `127.0.0.1`, and the server CA must accept the client
certificate. Resolve relative credential file paths from the approved profile's
directory. Keep PostgreSQL and TLS secrets in those separate files.

Use an approved isolated journal topic and registry lease for capture. This
command starts the normal Parser and publishes through its normal owner path.
The collector reads the committed pair or handoff over mTLS and retains the
profile and original config digest. Offline replay verifies both inputs before
constructing an auditor-only config without Kafka, PostgreSQL, or HTTPS
credentials. The resulting transport evidence is limited to normal owner
publications under the approved topic. For independent Kafka topic ID and
physical offsets, retain the separate native checkpoints described in the
[integration guide](../../integration/README.md#首批链区块解析窗口).

New Parser-only captures pin the raw genesis and block response digests for
both Banks in `capture.json`. Supply its independently approved SHA-256 when
using retained responses for the strict launch check. Older captures can still
be replayed, and a fresh independent finalized RPC can witness their Banks.
For the launch check, use `--solana-scope-sha256 FILE SHA256` to pin each approved
scope file outside the capture directory. A scope handoff qualifies when its
approved `after` pool set also has a qualifying same-scope pair.

For `solana:mainnet-beta`, use an independently operated HTTPS finalized RPC.
The normal Parser, Parser-only capture and replay compare normalized hosts
against the primary Yellowstone source, its failovers and any normal chain RPC
in the Owner configuration. Changing a port or switching between known aliases
of the same provider cannot satisfy this check. Confirm the operators and
underlying nodes when approving endpoints with different hostnames.

```sh
source-evidence-rust --verify-bank-pair --config /path/to/config-test.yaml --chain solana:mainnet-beta \
  --first /path/to/parent-segment "$parent_checksum" "$parent_slot" "$parent_hash" \
  --second /path/to/child-segment "$child_checksum" "$child_slot" "$child_hash"
```

For a planned addition to the published pool set, use `--expected-scope-handoff`
with an independently approved JSON object containing `before` and `after`
arrays of pool IDs. The Yellowstone source needs `catalog_discovery`, with the
startup catalog matching `before` and enabled candidates for the additions.
The Parser retains the two committed publication references, original source
evidence, and their journal records within one writer epoch. The authenticated
`GET /internal/chains/{chain}/scope-handoff?after={journal_seq}` returns the next
committed handoff, or `null` while none is available. The collector can recover
the exact pair after a newer Bank has replaced `/baseline`. On reads after a
restart the Parser rechecks both finalized witnesses against the recorded
blocks. It matches the previous session, WAL cursor and digest, Bank ID,
manifest and catalog to the transition proof. Current records also bind the
previous account commitment and catalog revision. The original format omitted
all four optional lineage fields on both observations. A missing field in a
current record does not by itself select that legacy format.

For both ordinary Bank pairs and handoffs, the Parser checks each baseline's
record ID, pool payload hash and scope before returning the journal records.
The collector checks the witnesses and handoff origin before fetching the
archive. These checks establish internal consistency. Independent validation
still requires replaying the original WAL and Bank records.

Older builds use
live baseline sampling. Replay
requires the approved sets again. It uses `--verify-scope-handoff` with the same segment
and Bank pin syntax as above. The auditor verifies the new session's
certificate, then binds its old native manifest, account commitment and WAL
cursor to the independently rebuilt old Bank. When the new session replayed
intermediate Banks before publication, the report records the certificate's
anchor separately from the published Bank. The auditor can verify an account
boundary across sealed segments. The capture records the observed publications
and their journal references.

```sh
python3.11 -B integration/tools/acceptance/r01_public_catalog_solana_bank.py capture-native-archive \
  --parser /path/to/chain-parser-rust --auditor /path/to/source-evidence-rust \
  --source /path/to/yellowstone-source.json --witness-endpoint "$finalized_witness_rpc" \
  --parser-only --expected-scope-handoff /path/to/approved-scopes.json --output /path/to/new-capture

python3.11 -B integration/tools/acceptance/r01_public_catalog_solana_bank.py replay-native-capture \
  --auditor /path/to/source-evidence-rust --capture-directory /path/to/new-capture \
  --offline-witness --expected-scope-handoff /path/to/approved-scopes.json --output /path/to/new-replay
```

The Parser can also return the retained native Bank report through an authenticated
internal request. Use `GET /internal/chains/{chain}/history-native-bank/{segment}/{checksum}/{slot}/{blockhash}`
with the configured Bearer token. The segment is the directory name under that
chain's retained Yellowstone archives. The checksum pins `OWNER_SEGMENT.json`
and the slot and blockhash select a Bank within the verified segment. The endpoint
can read a retained segment while the current chain is still recovering. It runs
the same complete audit as the offline command and returns an evidence-only
report without publishing online state. An individual chain accepts one such read
at a time, with a 30-second deadline and a 32 MiB response limit.

Save that response and pass `--owner-report` to `verify-native-archive` with the
same checksum, chain, slot and blockhash. The command still checks the independent
finalized RPC witness before supplying the report to historical quote or native
transaction replay.

The `terminal_audit_jobs_do_not_block_two_budgeted_wal_rotations` regression
creates a sealed archive across two source sessions. Set
`XONE_SOURCE_EVIDENCE_RUST` to the absolute path of the built binary when
running the test to compare the command's JSON with the in-process audit.

## Reproducible checks and scope of evidence

Use Rust 1.90.0 through rustup (the host also has an older system rustc):

```sh
export PATH="$HOME/.cargo/bin:$PATH"
cargo +1.90.0 test --locked -p xone-solana-ingest --test owner_scope --test manifest_tail --test normal_yellowstone
cargo +1.90.0 test --locked -p xone-solana-ingest --lib --test scope_recovery --test async_frame_wal --test stream_wal
cargo +1.90.0 clippy --locked -p xone-config -p xone-solana-ingest -p xone-bank-source --all-targets -- -D warnings
cargo +1.90.0 fmt -p xone-config -p xone-solana-ingest -p xone-bank-source -- --check
```

From `chain-parser-rust`, run the controlled quote tests with a separately built
Router binary and its `config/config-test.yaml`. They cover competing CPMM and
Whirlpools pools, a two-hop route whose CPMM vault changes in the next finalized block, and bidirectional Raydium
CLMM quotes across an AmmConfig fee change.

```sh
XONE_LIVE_YELLOWSTONE_ROUTER=/absolute/path/to/dex-router \
XONE_LIVE_YELLOWSTONE_ROUTER_CONFIG=/absolute/path/to/router/config/config-test.yaml \
  cargo +1.90.0 test --locked -p xone-solana-ingest --test normal_yellowstone \
  finalized_stream_quotes -- --ignored
```

Controlled tests use real local TCP/gRPC, normal Parser, actual RocksDB, owner
prepared recovery and the native observer's separate Bank-read fixture. Native
patch applicability is verified against the pinned public source files. Full
patched Agave binary build/run, a live PostgreSQL/Kafka failure matrix, mainnet
qualification and capacity SLOs require their respective operating environments;
the controlled checks do not establish those properties.

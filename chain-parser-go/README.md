# chain-parser-go — Go区块解析服务

EVM链身份握手、固定blockHash当前池读取、receipt/log完整性、Pebble本地事务journal、undo、HEAD_FIRST和独立analytics Job。正式启动使用 RPC 数据源。

公共协议及 Go/Rust 生成类型统一位于相邻的 `../common/protoc`，服务构建只使用生成类型。`test/contracts` 仅保留本服务使用的测试向量；合成样本位于 `test/fixtures`，正式启动入口只使用 RPC / journal，不读取调试样本。

```bash
make check
make check-config
make run
# 或者
./bin/chain-parser-go --config config/config-dev.yaml
```

Make会使用本项目锁文件。`make check`包含格式、静态检查、测试、契约和二进制构建；Go包含race检测。RocksDB需要C++与libclang；Rust固定1.90.0。配置校验失败在外部写入前终止；配置了 API 认证时，显式 token 至少24字符。PG DSN等部署凭据仍保留文件引用。

## 区块追踪

`quote-head` 在最新头高于已发布快照时，按固定高度逐块回查至快照，校验父哈希、区块高度和时间顺序。换源时重新确认已选链头并重读父链。原生证明沿用 `max_headers` 和字节上限，普通路径最多读取 512 个头。超出预算或链路不完整时拒绝本次观测。

可选的 `logging.trace_sample_every` 取 1 至 1000000 的整数，省略时为 100。普通成功块取 SHA-256(`chain_key`、换行、`block_hash` 拼接) 的前 8 字节大端整数，对配置值取余，余数为零才记录。错误和重组跳过采样过滤。异步日志仍受级别、单条大小和队列容量限制，可用 `xone_log_dropped_total` 观察丢弃。

`block_pipeline_trace` 按基线、顺序块、并行窗口中的每个提交块、Avalanche 结算边界及重组记录。并行块的 `duration_us` 从窗口开始计至该块提交，失败的同步尝试计入恢复所耗时间。失败和恢复可各有一条记录。已知块的 `trace_id` 取上面摘要的前 16 字节，`span_id` 用阶段和开始时间区分本次尝试。只有已发布快照附带版本和序号。无法确定块哈希时省略哈希，按链、阶段和时间生成独立追踪标识。只记录错误分类，省略原始错误、请求及池地址。

区块事实解码、暂存流水线解码和死信回放的解码器触发 `panic` 时，当前解码返回 `DECODER_PANIC`，丢弃部分结果，不记录异常载荷。在线读取沿用 RPC 原件留存流程。暂存流水线已归档的原件进入隔离，回放失败保留隔离状态，修复后可重新回放。提交阶段的异常不在解码保护范围内。

## 接口

公开诊断：GET /health/live、/health/startup、/health/ready、/metrics。配置了 `api.auth_token` 时，内部接口要求 Authorization: Bearer 凭据。可选凭据通过 `api.auth_token` 显式配置；为空时不启用该认证，不生成开发凭据文件。

`GET /health/ready` 供负载均衡基础检查，任一链就绪即返回 200。按链调度使用 `GET /health/ready/{chain}`（如 `evm:1` 或 `evm%3A1`），就绪、未就绪、未配置分别返回 200、503、404。响应含 `chainKey`、`ready` 和 `reason`，就绪时原因为空串。
`GET /health/ready/chains` 并行检查所有链，始终以 200 返回配置顺序的 `chains` 数组，共享 `journal.request_timeout_ms` 预算。原因码包括 `NO_BASELINE`、`STATE_UNAVAILABLE`、`BASELINE_TOO_OLD`、`BASELINE_FUTURE_TIMESTAMP`、`WRITER_UNAVAILABLE`、`PROBE_TIMEOUT` 和单链查询的 `UNKNOWN_CHAIN`。
`/metrics` 的 `xone_parser_chain_ready{chain="..."}` 仅表示本地状态可读且时间有效（1 或 0），不查询 Kafka 模式下的 writer 权限。抓取超出上述预算时返回 503。

`/metrics` 按链报告本进程最后一次成功发布的公开检查点。`xone_checkpoint_observed` 在首次成功前为 0，此时没有年龄样本。成功后为 1，`xone_checkpoint_age_seconds` 按当前时间减去检查点来源区块时间计算，精确到毫秒，负值按零处理。配置远端时须完成远端发布流程。失败保留上次记录，重复发布同一快照不会重置年龄。重启后重新统计，指标不证明检查点当前仍可恢复。

`GET /metrics` 按 `chain` 标签报告在线状态库的 Pebble 统计。`xone_pebble_wal_written_bytes_total` 为累计写入量，`xone_pebble_wal_disk_bytes` 包括在用和待清理的 WAL 文件，`xone_pebble_disk_bytes` 是 Pebble 估算的总占用。`xone_pebble_flushes_total` 与 `xone_pebble_compactions_total` 分别统计刷盘与压缩次数，同时输出 `xone_pebble_flushes_in_progress` 和 `xone_pebble_compactions_in_progress`。`xone_pebble_compaction_seconds_total` 包含进行中压缩已用的时间，`xone_pebble_compaction_debt_bytes` 是估计待压缩量。累计指标按本次打开的库计数。暂停报价期间仍可采样，库关闭后不再输出。

GET /internal/chains/{chain}/baseline、/status、/journal?after={seq} 提供owner池状态和版本；链ID包含冒号，例如 evm:1。历史与在线namespace分离；本地旧cursor不能直接使服务ready。解析服务不生成路由/用户兑换量。

`GET /internal/chains/{chain}/source-status` 的 `recovery` 在当前范围合格时提供 `baseline_source`、`baseline_age_ms` 和 `bounded_tail_bytes`。正常 owner 从链上固定块读取，来源为 `CURRENT_CHAIN_STATE`。测试注入的快照标为 `INJECTED_SNAPSHOT`。基线年龄从该代基线区块时间算起，后续增量只更新在线状态年龄。发布锚点与基线相同时，追赶增量为零。完整账户载荷、历史回补和写入前恢复日志游标的读取均不计入。对应指标为 `xone_baseline_source_info`、`xone_baseline_age_seconds`、`xone_bounded_tail_bytes`，在授权过期、停用或范围不匹配时隐藏。

可在 Go Parser 的 `history.evm_rpc_urls` 为指定链配置专用历史来源。每链使用 2 至 8 个 HTTP 或 HTTPS 地址，历史地址的主机和端口须彼此区分，并与该链在线和状态证明 RPC 区分。回补使用独立连接、限流和来源资格，继续核对链 ID、创世块、区块与完整回执。来源不足或见证不一致时，任务进入队列重试。必要见证来源返回含有效 `Retry-After` 的 HTTP 429 或 503 时，队列将截止时间并入重试退避，状态显示 `HISTORY_SOURCE_RATE_LIMITED`。来源冷却上限为一分钟。未配置专用来源的链继续复用在线端点和先前的限流设置。

```yaml
history:
  enabled: true
  namespace: history
  online_write_permission: false
  max_worker_share: 0.15
  evm_rpc_urls:
    "evm:1":
      - https://archive-a.example.invalid
      - https://archive-b.example.invalid
```

认证的来源状态接口通过 `history.rpc_source` 与 `history.provider_observations` 报告回补模式和各来源的请求观测。地址区别由配置校验，实际提供商故障域仍需部署验收。

生产服务启用 `service.require_independent_sources` 后，每条链的 `chains[].rpc_sources` 必须与 `rpc_urls` 按下标对应。`provider` 和 `failure_domain` 由运维填写，用于声明来源的提供商和故障域，程序不能证明两者在现实中真正独立。来源身份数量或字段无效时返回 `SOURCE_IDENTITY_INVALID`，缺少两份可声明独立来源时返回 `INDEPENDENT_SOURCES_REQUIRED`。

正式 analytics 入口仅接受 `service.role=analytics`、`service.mode=journal`，按 `chains[].analysis_interval_ms` 读取分析间隔；离线事件回放通过独立的 `bin/fixture-parser-go --replay <events.json> --output <result.json>` 调试入口执行。

## 范围与证据

完整功能与未完成条件记录于上层 DEVELOPMENT_PROGRESS.md（唯一项目进度记录）。HTTP日志、重启和合成数据只能证明本地实现，不能替代Kafka事务、PG租约、真实链/协议数学、独立执行、多区HA及容量验收。

## Kafka 与 PostgreSQL 连接

配置完整的`control`与`journal.kafka`字段后，可选择`journal.transport=kafka`。两个解析器使用PG租约和Kafka stable transactional.id；本地prepared不可见，Kafka COMMIT成功后原子保存state/seq/cursor。路由器取owner `/internal/chains/{chain}/bootstrap` 的同批snapshot/cursor，使用独立replica identity读取完整固定分区，禁自动offset提交。超出有界尾窗时重新恢复当前checkpoint。

生产模板启用 Kafka 和 PostgreSQL mTLS。现场 mTLS、真实 ISR、多区故障和完整 reorg 协议仍待验收。第7章逐条实现核对及专用基础设施报告位于上层 docs/requirements 和 integration/artifacts/local。`VERIFIED` 仍需独立执行后端。

## 环境配置与调试

使用静态池清单的在线 EVM 链可同时设置 `baseline_attempt_budget_ms` 和 `max_initial_pool_deferrals`（整数 1–31）。默认关闭暂缓。首次建基线时，如果首批最多 32 个池中有池出现可定位的特定读取错误（如 HTTP 503），解析器可在同一截止时间内重读其余池。每次暂缓一个池，不从下一批补位。超出上限、没有剩余池或链身份校验失败时，本次建基线失败。已有发布范围、分叉恢复和显式扩池请求不允许这样缩小范围。

首次发布后，查看 `GET /internal/chains/{chain}/source-status` 的 `recovery.initial_deferred_pools` 可获得暂缓池的 ID、协议和错误码。数据源恢复后，向 `POST /internal/chains/{chain}/ensure-pool-scope` 提交 `pool_ids` 和当前的 `expected_online_generation`。扩池成功后，相应记录自动清除。暂缓清单仅存于内存，重启后恢复已发布范围，排查遗漏时需与静态配置比对。

在线 EVM 链可以在 `chains` 的单链配置中添加可选的 `startup_priority`。下面的示例以 Ethereum 的 WETH、USDC 和一个近期活跃池为调度线索。

```yaml
startup_priority:
  recent_pools:
    - "0xb4e16d0168e52d35cacd2c6185b44281ec28c9dc"
  core_tokens:
    - "0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2"
    - "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48"
  protocols:
    - "uniswap-v3"
    - "uniswap-v2"
```

三个列表至少填一个，每个已填列表支持 1 至 1024 个互不重复的值。地址使用小写非零地址，单例池使用管理器地址与池哈希组成的 `地址/哈希`。协议填写解析器的协议标识。`recent_pools` 由配置方提供，列出的地址仍须通过正常准入和当前状态检查。

冷启动首批最多恢复 32 个池。候选超过上限时，先按近期池列表顺序，再按命中核心代币的数量和列表顺序，最后按协议列表顺序选择。多资产池取排名最靠前的两个不同核心代币。并列时保持原顺序。动态发现只在同一已验证区块的候选内排序，并受目录上限限制。省略配置时保留原有顺序。已发布范围和通过 `ensure-pool-scope` 请求增加的池不受首批上限裁剪。报价可用范围以实际发布的快照和报价响应中的 `quality.candidateScope` 为准。

认证接口 `/internal/chains/{chain}/source-status` 中的 `recovery.last_failure` 记录最近一次基线恢复失败的 `error_code`。能确定在哪个池读取失败时，同时返回 `pool_id` 和 `protocol`。例如，读取第二个池时节点返回 503，状态会标明该池及 `RPC_TRANSIENT`，这不能单独证明池已失效。之后若区块头读取失败，新的链级原因会替换旧记录，不再列出该池。新基线发布成功后清除记录。诊断按链保存在内存中，不参与就绪判定。

节点能力检查未通过或结果过期时，状态请求在本地返回 `PROVIDER_CAPABILITY_NOT_READY`，允许在原有重试预算内切换到具备相应能力的节点。单次 `eth_call` 和 V3 tick 批量读取使用相同的能力检查。生产实例自动刷新探测。使用 `head-step-v1` 的验收实例按指定区块推进刷新，长时间停在同一高度时，已有能力结果仍会到期。

启动、同步和目录准入日志保留 `error_code`。RPC 客户端能识别传输故障时还会记录 `rpc_phase`（发送请求或读取响应体）和 `rpc_reason`（如 `connection_refused`、`truncated`）。这两个字段不包含节点 URL、请求参数或底层错误原文。历史证明超出节点可用窗口时应单独检查 `RPC_PROOF_WINDOW_UNAVAILABLE`。

即使落后块数在 `startup.max_tail_blocks` 以内，逐块追赶也要求每个待提交块满足该链的时效限制。解析器核验整段父子关系后，如果首个待提交的中间块已经过期，会直接按已观测的链头重建基线，把跳过的区间登记为历史缺口。仅旧游标过期时仍可逐块追赶。Avalanche 原子结算继续按整组的终块判断时效。

在 `/internal/chains/{chain}/source-status` 查看 `recovery.expired_tail_reanchor_attempts`，或查询 `xone_expired_tail_reanchor_attempts_total`。计数表示因中间块过期而尝试重锚的次数，恢复结果需结合最新发布高度和就绪状态核对。

在线 RPC 解析器可在每个 EVM 链配置中设置 `baseline_attempt_budget_ms`。例如，设为 `15000` 时，一次 HEAD_FIRST 基线采集共用 15 秒。启动时从首次链身份核验开始计时，运行中从重新选取基线开始。切换数据源、重试和状态验证均沿用本次截止时间。省略时沿用原有时限，显式填写时须为正整数毫秒。

初始探测等待和写入会话恢复先行完成。达到采集时限后返回 `BASELINE_ATTEMPT_BUDGET_EXCEEDED`，迟到的结果不得提交。父请求和租约原有的限制仍然有效。写入代次分配及已开始的持久提交沿用各自的超时规则。采集时限不改变状态新鲜度、最终性和就绪条件。

Kafka 新主接管时，完成物理 Topic 绑定、旧主隔离和已提交序号核对后，优先使用备用副本锚定扫描取得的最新完整提交（`STANDBY_CHECKPOINT_AND_KAFKA`），也可使用完整尾窗扫描取得的近期快照（`RECENT_VERIFIED_SNAPSHOT`）。两者都从事务日志读取池状态，本地镜像只提供扫描起点。新写入的 COMMIT 头 `XONE_EVM_RECOVERY_V1` 绑定本次 Unit 载荷和冻结的链及池配置摘要。新主仍要获取当前区块并核验身份、终局、收据、依赖与固定锚点。只有完整区块引用相同且配置、版本和范围一致才可省去重复的池读取。

同块候选本地核验使用剩余读取预算的四分之一作为截止点，同时受当前 RPC 的预计完成时间约束。旧记录缺头、配置变化、已知重组、撤销或要求完整 HTTP 离线重放的 `raw_maintenance` 模式使用正常链上读取。每次接管最多尝试一次。

若旧提交略早于当前锚点，原生承诺模式可在基线年龄和 `startup.max_tail_blocks` 内核对跨块状态。新主复用已取得的终块收据和当前完整池状态，沿父哈希固定中间块，核验逐块收据、协议事件及适用的父子状态跃迁。相邻块无需额外 RPC。旧池状态不会因缺少事件而直接沿用。探测最多使用扣除租约提交保留时间后剩余预算的四分之一。超时、历史源不可用、缺少逐块完整事件覆盖或超过 `journal.max_payload_bytes` 时沿用本次正常链上读取。强制见证失败、父链断裂或状态冲突则拒绝发布。

跨块对齐复用正常提交时的状态校验。完整 V2 池从旧提交的储备和累计价开始复算，核对窗口内第一笔兑换和最后一次 Sync 的时钟。集中流动性池按适用的协议和覆盖范围检查跨 tick 变化，Trident 按块顺序核对最后一次 Sync 的份额。上述状态冲突直接阻止发布。

跨块核验通过后，基线来源和年龄按旧提交计算。`bounded_tail_bytes` 累加旧提交之后至终块（含）逐块引用及收据的规范化 JSON 字节数。`scope_owner_committed` 记录该值和核验块数 `tail_events`。仅终块按新代提交，历史缺口仍由回补流程处理。

启用 `raw_evidence` 时，正常采集当前 RPC 原件，另将实际采用的 Kafka Unit 原始 Protobuf 写入同链归档。事件 `baseline_unit_archived` 记录原件 ID、SHA256 和来源位置 `kafka-unit/物理TopicID/分区/BEGIN偏移/COMMIT后偏移/配置摘要`。单条超出原件大小限制时改用链上读取，归档写入失败时停止发布。动态目录启动时在内部固定的链头仍可使用同块候选，指定区块补池保持独立读取。

配置基线预算且同链有多个不同 RPC 时，在线当前状态读取优先使用预计最快取得合格快照的来源。首次按配置顺序，后续用正常读取尝试未采样或样本已满 5 分钟的来源。有效估计与新耗时各占一半。失败来源冷却 30 秒，仍可参与回退。身份核验、独立见证和指定块恢复保持原有顺序。范围变更或进程重启后重新采样。

认证接口 `/internal/chains/{chain}/status` 的 `baseline_rpc_selection` 展示来源标识、耗时估计（微秒）、成功和失败次数、冷却状态与混源读取数。耗时从状态读取开始，包含快照和锚点校验，只有发布成功后才更新估计。多源共同完成的状态读取记入 `mixed_reads`，不更新单源估计。`last_selected_id` 表示最后一次计入估计的来源，就绪状态仍以 `ready` 为准。

`config` 只有 `config-dev.yaml`、`config-test.yaml`、`config-prod.yaml` 三个完整配置文件，不使用 manifest、配置版本、文件清单或文件摘要。`make run CONFIG=config/config-test.yaml` 可选择环境；`--check-config` 只校验所选文件，不连接数据源。

开发配置通过 MEV Blocker 和 PublicNode 连接 Ethereum 主网，以 finalized 块锚定 Uniswap V2 DAI/WETH 池，核验正文、回执和状态证明。服务监听本机 8091 端口，测试配置供本地回归使用。部署时需填写真实 RPC、Kafka 和 PostgreSQL 地址，并挂载认证材料。PostgreSQL 的 DSN secret 须显式包含 `sslmode=verify-full`、`sslrootcert`、`sslcert` 和 `sslkey`。客户端在 PostgreSQL 启动认证前完成 TLS 握手，验证服务端证书和主机名，并要求服务端请求客户端证书。Kafka 使用 `security_protocol=SSL` 及 `tls_ca_file`、`tls_cert_file`、`tls_key_file`，broker 需强制验证客户端证书。`--check-config` 会读取证书和私钥，检查证书格式与密钥匹配情况。

生产模板的 HTTP API 通过 `api.tls` 启用 mTLS，三个文件分别是客户端 CA、服务端证书和服务端私钥。相对路径以服务配置目录为基准。客户端访问监听器须提供受信任的客户端证书，`/internal/` 同时继续使用 `api.auth_token`。开发配置省略 `api.tls` 时沿用 HTTP。gRPC StateControl 的 mTLS 仍待接入。

原生区块模式下，移动链头、Avalanche 已结算头和报价最新头查询遇到暂不可用的 RPC 时，可在同一总期限、响应字节与头部配额内尝试备用来源。已有正向观察时继续核对固定高度和哈希。确认目标后，备用来源按同一高度读取正文及复核，明确冲突立即终止。正常区块发布仍执行收到的正文、回执和来源见证检查。

固定块账户证明遇到主源不可用、限流、单源超时或缺少证明方法时，可在同一执行状态根和剩余预算内改查备用来源。备用来源须自行通过链 ID 与 genesis 检查，验证通过后供同一池的后续账户查询优先使用。配置 `proof_rpc_url` 时由指定来源提供账户证明。

若指定归档源按高度提供历史证明，可同时设置 `proof_rpc_block_number: true`。请求使用已验证目标块的高度，账户和存储证明继续用该块原有的状态根验证，块、回执及合约字节码读取仍沿用原来源。

V3 类池的存储证明默认每次请求 20 个槽。专用归档源确认支持更大批次后，可设置 `proof_rpc_storage_batch_size`，上限为 256。单块证明预算与每个槽的验证规则仍适用。

V3 池可通过 `v3.tick_read_batch_size` 批量读取初始化 tick。省略或设为 0、1 时逐条发送，2–16 时把固定于同一块哈希的 `eth_call` 合并为 JSON-RPC 批次。端点需支持批量请求，限流按批次内调用数计费。解析器校验每项响应并按 bitmap 顺序发布完整 tick 列表。

Base 和 Arbitrum 的 Uniswap V3 池可启用 `v3.tick_read_multicall`，同时省略 `tick_read_batch_size`。解析器在同一块哈希核对 Multicall 合约代码摘要，再以每组最多 64 项读取初始化 tick，并验证返回的执行高度与结果顺序。

Ethereum 原生区块模式可启用 `uniswap_v2_state_proof`。该模式从同一区块的 Factory 和 Pair 账户证明直接读取官方 Uniswap V2 普通池的储备，验证原版 runtime 哈希、双向注册、代币顺序和锁状态。静态与动态池使用同一证明入口，费用固定为 `3/1000`。该模式提供储备报价模型的状态证据。完整成交上下文使用已有的 `uniswap-v2-complete`。公开发现与报价验收入口为 `integration/tools/acceptance/r02_public_factory_process.py --case ethereum --uniswap-v2-state-proof --restart-owner`。

在原生区块模式下，`uniswap_v3_state_proof` 为链内所有官方 Uniswap V3 池启用报价状态证明。静态或动态池都须匹配内置官方 Factory 的地址和代码摘要。解析器以固定块 `eth_getProof` 验证 Factory 双向注册、费级对应的 tick spacing，以及池价格、流动性、协议费、bitmap 和初始化 tick 的报价字段。证明与正常区块读取共用预算；缺失或值冲突会使本次状态读取失败。连续采集和归档回放可用 `integration/tools/acceptance/public_evm_window.py --uniswap-v3-state-proof` 采集固定公开池的验收证据。

启用 `uniswap_v3_swap_fees` 可在同一块哈希读取全局手续费增长、协议手续费余额和已覆盖 tick 的两侧 `feeGrowthOutside`。同时启用 `uniswap_v3_state_proof` 时，以上字段也按同一状态根校验。该开关默认关闭，旧快照和归档保留原有字段。

启用 `uniswap_v3_swap_oracle` 可在同一块哈希采集最新 Oracle observation、环参数和已覆盖 tick 的累计字段。此开关默认关闭，可独立于手续费采集启用。配合 `uniswap_v3_state_proof` 时，环参数、最新 observation 和 tick 的累计字段都绑定到该块状态根。

BNB Smart Chain 原生区块模式支持 `pancake_v2_state_proof` 和 `pancake_v3_state_proof`。Pancake V2 从原部署 Factory 与 Pair 的证明直接读取储备。Pancake V3 绑定内置 Factory 和原版池运行时代码，使用自身存储布局核验普通池的报价字段、锁状态及空 LM 指针。

启用 `pancake_v2_state_proof` 后，可再开启默认关闭的 `pancake_v2_swap_state`。解析器校验同一块的锁、储备时间戳和双侧累计价格，对两种代币分别用已证明的代码和存储执行池余额读取，结果写入 `v2.swap`。缺证明或余额查询超出支持范围时拒绝发布。协议仍为 `pancake-v2`，费率为 25/10000。此开关不验证代币转账行为。

启用 `pancake_v3_swap_state` 时，Go 为 BNB Smart Chain 官方无 LM Pancake V3 普通池同时采集并证明手续费增长、协议费余额、最新 Oracle observation 和覆盖范围内 tick 的累计字段。该开关默认关闭，需配合 `pancake_v3_state_proof` 或 `pancake_bsc_lm_state_proof` 使用。

BNB Smart Chain 的第四代 Pancake V3 LM 池可启用 `pancake_bsc_lm_state_proof`。同块证明覆盖 Pool、Factory、MasterChef、第四代与三代前置 LM 的报价存储，以及两种代币的 `balanceOf`。普通池也使用 Pancake V3 状态证明。配置的 LM 指针变化后，解析器先证明新指针，再触发动态目录重新准入。设置 `XONE_BSC_LM_ARCHIVE_PROOF_RPC` 后，可用 `go test ./internal/service -run '^TestNativePancakeBscLmHistoricalPointerProofs$'` 核验迁移前后的两个固定状态根。

Base 的 Aerodrome V2 和 OP Mainnet 的 Velodrome V2 支持 `op_stack_v2_state_proof`。静态池和发现池从同块 Factory、Pool clone 及实现账户的证明获取储备、精度和费率。启用时须匹配原部署 Factory 和实现，并按各自布局验证注册和费率覆盖。

Base 原版 Aerodrome Slipstream 可启用 `slipstream_state_proof`。常规解析使用同一区块的状态根核验 Factory 登记、池价格、流动性及 tick。带费用上下文的池还核验费用模块、Voter、调用方、预言机、奖励状态和代币余额。USDC 余额核验绑定该块的代理实现。动态发现、重启和连续块验收入口支持 `--slipstream-state-proof`。

Arbitrum One 原版 SushiSwap V2 可启用 `sushiswap_v2_state_proof`。静态池与 `PairCreated` 动态发现共用同块验证，核对 Factory 双向登记、Pair 代码、代币顺序、锁和储备。验收入口支持 `--sushiswap-v2-state-proof`。历史区块超出普通 RPC 的证明窗口时，可通过 `XONE_ARBITRUM_STATE_PROOF_RPC` 为验收进程配置归档证明来源。

原生状态证明优先用 EIP-1898 区块哈希请求 `eth_getProof`。节点明确拒绝该参数时，同一证明批次可改用已验证的目标高度。账户和存储仍以该目标的已验证执行状态根为准。已识别的证明窗口超限响应会触发普通来源之间的切换，归档同样保留请求参数及原始响应。

配置结构、重复键、字段取值检查仍保留。运行中使用的配置/报价上下文指纹为派生业务数据，不是配置包 SHA256 校验；公开指纹不包含 API token。

显式离线调试：

```bash
make debug-build
./bin/fixture-parser-go --config config/config-test.yaml --fixtures test/fixtures
```

调试程序与正式服务二进制分离，不包含在运行镜像中；Rust 调试程序仅在启用 `debug-fixtures` feature 时构建。集成测试自行生成临时配置和凭据，并明确选择调试入口。

正式服务入口为 `cmd/chain-parser/main.go`；测试资源统一在 `test/` 下，按 `contracts`、`fixtures`、`cmd` 分类（仅有调试程序的服务包含 `test/cmd`）。

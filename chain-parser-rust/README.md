# chain-parser-rust — Rust区块解析服务

Solana来源会话/依赖屏障、skipped范围证明、限定CPMM账户布局、当前账户RPC基线、RocksDB持久状态和HEAD_FIRST。默认开发入口从主网 RPC 读取当前账户。Yellowstone 流与独立执行后端另行验收。

公共协议及 Go/Rust 生成类型统一位于相邻的 `../common/protoc`，服务构建只使用生成类型。`test/contracts` 仅保留本服务使用的测试向量；合成样本位于 `test/fixtures`，正式启动入口只使用 RPC / journal，不读取调试样本。

```bash
make check
make check-config
make run
# 或者
./target/debug/chain-parser-rust --config config/config-dev.yaml
```

Make会使用本项目锁文件。`make check`包含格式、静态检查、测试、契约和二进制构建；Go包含race检测。RocksDB需要C++与libclang；Rust固定1.90.0。配置校验失败在外部写入前终止；配置了 API 认证时，显式 token 至少24字符。PG DSN等部署凭据仍保留文件引用。

## 接口

公开诊断：GET /health/live、/health/startup、/health/ready、/metrics。配置了 `api.auth_token` 时，内部接口要求 Authorization: Bearer 凭据。可选凭据通过 `api.auth_token` 显式配置；为空时不启用该认证，不生成开发凭据文件。

`/metrics` 按链报告本进程最后一次成功发布的公开检查点。`xone_checkpoint_observed` 在首次成功前为 0，此时没有年龄样本。成功后为 1，`xone_checkpoint_age_seconds` 按当前时间减去检查点来源区块时间计算，精确到毫秒，负值按零处理。配置远端时须完成远端发布流程。失败保留上次记录，重复发布同一快照不会重置年龄。重启后重新统计，指标不证明检查点当前仍可恢复。

`xone_rocksdb_metrics_available` 表明当前能否读取在线库统计。锁忙、库关闭或属性不可用时输出 0，并省略其余存储样本。读取成功时输出 1 和按链统计的 WAL 写入、刷盘写入、压缩读写累计字节数，以及进行中的刷盘数、压缩数、SST 文件字节数和预估待压缩字节数。累计值从每次打开数据库开始计数。SST 空间不包含 WAL。

GET /internal/chains/{chain}/baseline、/status、/journal?after={seq} 提供owner池状态和版本；链ID包含冒号，例如 solana:mainnet-beta。历史与在线namespace分离；本地旧cursor不能直接使服务ready。解析服务不生成路由/用户兑换量。

## 范围与证据

完整功能与未完成条件记录于上层 DEVELOPMENT_PROGRESS.md（唯一项目进度记录）。HTTP日志、重启和合成数据只能证明本地实现，不能替代Kafka事务、PG租约、真实链/协议数学、独立执行、多区HA及容量验收。

## 区块追踪

`logging.trace_sample_every` 可设为 1 至 1000000 的整数，解析器默认 100。普通区块按 `SHA256(chain_key + "\n" + block_hash)` 前 8 字节的大端整数对该值取余，结果为零时输出 `block_pipeline_trace`。同一区块重试沿用相同的 `trace_id`，每次观测有独立的 `span_id`。失败和重组不受这一比例限制，仍受日志级别、单事件大小及异步队列限制。

`stage=baseline` 的 `duration_us` 覆盖一次基线恢复。`stage=yellowstone` 从连接开始或上次 Bank 处理结束计时，包含等待数据的时间。仅为连续性保留的 Bank 标记为 `intermediate`。已完成的基线或 Bank 在可立即读取匹配快照时附带代次和日志序号。没有合格区块哈希时省略哈希，无法确定 slot 时省略 `block_number`。分叉失败记录 `outcome=error` 和 `reorg=true`。追踪不输出原始帧、账户地址、节点 URL 或自由文本错误。

Yellowstone 进入发布流程后，`publication_us` 按微秒列出快照提交 `commit_snapshot`、读取及校验 WAL 提交凭据 `committed_wal`、写检查点 `checkpoint_committed` 和轮换判断及状态更新 `finalize_publication`。发生错误时只列出已经开始的步骤。四段计时不含等待数据及发布前验证，不能代替整个区块的 `duration_us`。

范围控制器在常规任务写入和准备提交时，只有同步写入成功才会将已验证的账本和精确编码一起放入当前存储的解码缓存。编码上限为 1 MiB。读取时仍从 RocksDB 逐字节比对，单独校验会话、授权与时效。

## 已接通的Kafka开发通道

配置完整的`control`与`journal.kafka`字段后，可选择`journal.transport=kafka`。两个解析器使用PG租约和Kafka stable transactional.id；本地prepared不可见，Kafka COMMIT成功后原子保存state/seq/cursor。路由器取owner `/internal/chains/{chain}/bootstrap` 的同批snapshot/cursor，使用独立replica identity读取完整固定分区，禁自动offset提交。超出有界尾窗时重新恢复当前checkpoint。

开发配置使用显式明文连接，生产模板启用 PostgreSQL 和 Kafka mTLS。真实 ISR、多区故障和发布验收记录见上层进度文档。`VERIFIED` 仍需独立执行后端。

## 环境配置与调试

生产服务启用 `service.require_independent_sources` 后，EVM 每条链的 `chains[].rpc_sources` 必须与 `rpc_urls` 按下标对应。Solana 的 Yellowstone 来源使用 `provider` 和 `failure_domain` 声明提供商与故障域，由运维填写，程序不能证明两者在现实中真正独立。来源身份数量或字段无效时返回 `SOURCE_IDENTITY_INVALID`，缺少两份可声明独立来源时返回 `INDEPENDENT_SOURCES_REQUIRED`。

Yellowstone 的 `baseline` 和 `quote-head` 内部读取可通过单个请求头 `x-xone-wait-bank-ms` 指定 1 至 100 毫秒的等待时间。省略、重复或非法值沿用原读取流程。只有当前已提交会话已组装出比上次发布更新的完整 Bank、仍在校验或发布时才等待。发布期间，owner 只有在上一份快照仍由同一会话、来源、目录和撤权代次授权，且引用未超过 `baseline_age_ms` 时才会在 `CHAIN_NOT_READY` 响应中附带 `publication.kind=BANK` 和 `publication.publishedRef`。该引用是发布开始前最后一次进入 `LIVE` 的已提交快照，不是就绪凭证，不能用于冷启动或恢复已暂停视图。无法证明时响应保持原样。停止、撤权、会话替换、来源或目录变化、存储不确定、错过目标槽位或过期时均拒绝读取。收到发布通知后仍会核对当前授权、快照、会话和目标槽位。此上限仅约束等待通知的时间。

如果带等待请求头的读取开始于 `LIVE`，在核对当前授权期间恰好遇到 Bank 发布，解析器只在原会话、来源、目录、WAL 代次及已发布槽仍一致时使用同一次订阅。新快照必须是原快照在同一范围、写入者及规范链纪元下的直接子块。不会重置通知计时或等待第二次发布。

带有效等待头的 `quote-head` 若在 LIVE 状态开始读取，首次快照校验或首次 RPC 期间恰逢下一个 Bank 发布，可在原请求截止时间内等待一次，并基于新快照查询 confirmed 头。若等待通知到期而 owner 仍能证明上一份快照有效，解析器会以该引用为锚读取真实 confirmed 头，并在 RPC 后再次核对同一引用、会话、撤权代次和待发布目标。证明保持不变时返回旧引用和真实 `observedHead`，若发布恰好完成且新快照是直接后继则沿现有一次重新绑定路径继续。新快照必须属于同一授权会话和范围，日志序号和在线代次各加一。第二次读到的头须与首次相同或为其直接后继。Solana 的 Bank 和 confirmed 头都可跳过空槽，但直接后继的槽号必须增大，父哈希必须等于前块哈希，块哈希必须变化，时间不得倒退。等待时以会话记录的实际目标槽为准。返回前再次核对快照与授权。撤权、停止、会话或来源变化、重组、过期、RPC 失败和非直接后继都会拒绝本次请求。

`quote-head` 从 confirmed 头沿 `parentSlot` 回溯到已发布 Bank，单来源最多核对 64 条父链接，跳过的空槽不计入链接数。每次读取核对父哈希、槽位和时间顺序，允许同秒。缺失中间 Bank、分叉或超出预算时，备用来源需在剩余时间内从头独立核对。 当待查父槽与 Bank 相距至少 12 槽时，每个来源至多发起一次批量预取，最多请求 64 个槽。按响应 ID 匹配槽位，只沿真实父链取用结果。遗漏、重复或越界 ID 使整批失效。明确拒绝批量格式或请求过大时可在原预算内改为单读，限流、节点故障或超时则切换来源。

在已提交的 LIVE 会话内，每条链最多保留一条完整核验过的路径。只有来源、创世哈希、会话、撤权代次、范围、所有权与规范分支一致，且当前已发布 Bank 与路径中的记录完全匹配时，才可按父槽及父哈希复用内部链接。链头、头的直接父块、Bank 的直接子块和 Bank 仍从同一来源读取。跨发布重查仍沿用同一截止时间。

如果带等待头的请求到达时 Bank 正在发布，解析器会固定当时的目标槽、会话和撤权代次。等待成功后，只有当前 LIVE 状态与目标一致、存储中的快照也指向该槽时，才按上述规则复用路径。该请求已经用完一次等待机会，读头期间再次发生发布或撤权会使请求失败。

范围交接时，如果旧会话已使用 HEAD 且核验记录仍匹配交接前的快照，解析器会在回放候选帧的同时，从新会话首个 Bank 重新核验完整父链。提交和 WAL 检查点完成后，核验任务才绑定到实际发布的首个快照。报价只使用已完成且匹配当前会话、授权代次和快照范围的结果，仍实时核对两端。预取未完成或失败时照常查询。撤权、停止或放弃交接会取消预取。

Yellowstone 启动或范围变化后，会先检查是否需要回放。没有持久化快照、范围未变或缺少可用的旧清单等情况可按正常流程继续。若因快照损坏、存储读取或目录校验错误而无法判断，会话保持未就绪，将错误码写入 `last_error` 并记录 `yellowstone_reanchor_required` 事件。解析器按 `reconnect_delay_ms` 等待后重新检查，停止请求可打断等待。

首次快照校验若因完整 Bank 正在发布而中断，解析器会核对中断时的会话和目标槽位，并在发布后重做授权、存储和快照检查。其他读取错误不触发等待。若首读已跨过一次发布，后续再切换 Bank 将终止该请求。`quote_head_failed` 事件记录链、失败阶段和限定的错误码，不包含请求头或上游响应正文。

Yellowstone 首次启动、回放窗口过期或接管其他节点的 Kafka 水位时，新建历史缺口只延伸到已验证 Bank 的父槽位。父槽位之后、当前槽位之前的跳槽已由流组装器逐一验证。例如已提交槽位 100，当前槽位 104，父槽位 101，则只登记缺口 101。若父槽位是 100 且哈希一致，便没有新增缺口。与已提交终局块冲突的父引用仍会阻止发布。没有新增缺口不能单独证明来源支持回放。

若首次发布前已经组装多个 Bank，每段已证明的跳槽都从新增缺口中排除。首次启动时，若组装链为 99 → 101 → 102，101 仅作为中间 Bank 保存，首次发布 102 时登记 1–99 和 101 两段缺口。若已提交水位为 100，该组装链与终局记录冲突，拒绝发布。

在单链 `/status` 的 `recovery` 中查看当前合格快照的 `baseline_source`、`baseline_age_ms` 和 `bounded_tail_bytes`。对应的 Prometheus 指标为 `xone_baseline_source_info{chain,source}`、`xone_baseline_age_seconds` 和 `xone_bounded_tail_bytes`。RPC 完整读取和直接使用当前 Bank 时来源为 `CURRENT_CHAIN_STATE`，增量为零。注入快照标记为 `INJECTED_SNAPSHOT`。

同一会话使用已认证的父 Bank 对齐时，来源为 `RECENT_VERIFIED_SNAPSHOT`。年龄从父 Bank 时间计算。字节数统计父回执之后到本次提交回执为止的 Yellowstone protobuf 载荷，按 WAL 游标顺序计入，排除账户全量镜像、WAL 封装和历史重放。计数不可用时省略字节数。范围身份不匹配、会话授权失效、快照过期或暂停发布时隐藏对应指标。仅恢复检查点或对账已提交游标不会建立在线基线。

当同一来源的已认证父 Bank 与当前 Bank 满足同一会话、WAL 代次、直接父子关系、账户范围和预算时，恢复控制器同时校验两份候选。父 Bank 超出时间、帧数或字节预算时使用当前 Bank。同一链、来源和池范围下，优先给尚未采样的合格方案一次机会，随后按分片恢复到尾部对齐的实测耗时排序。仅成功发布后更新样本，新旧耗时各占一半，5 分钟后过期。普通 Router 副本的池快照缺少本地 Bank 账户和会话证明，不能作为独立认证的 Bank。

Yellowstone 仅在既有故障切换条件成立时重选节点。同一轮逐个尝试未访问的配置来源，先尝试无有效样本的来源，再按连接至首次合格发布的实测耗时选择。预热交接和未完成发布的连接不产生耗时样本。重放窗口全部过期时，回到首个报告过期的来源执行 HEAD_FIRST。切换后仍须完成该节点自身的 Bank 认证、来源验证和独立最终性见证。

在线 RPC 基线恢复失败时，认证接口 `/internal/chains/{chain}/status` 返回 `baseline_last_failure.error_code`。能确定阻塞池并核对配置时，附带 `pool_id` 和 `protocol`。共享账户或多池联合校验无法定位到单池时只保留错误码。多来源回退只报告最后一次失败。接口在没有可用快照时仍返回 503，已有合格快照时可同时查看当前引用和最近一次失败。

基线恢复成功后清除诊断。同一槽位、相同状态通过完整复验也会清除诊断，此时无需重复提交。记录按链保存在内存中，不参与就绪判定。

在线 RPC 解析器可在每个 Solana 链配置中设置 `baseline_attempt_budget_ms`。例如，设为 `2000` 时，一轮 HEAD_FIRST 基线采集最多占用 2 秒的 RPC 预算。该值只能收紧已有时限。省略时沿用原有时限，显式填写时须为正整数毫秒。Yellowstone 流使用自己的恢复规则，不接受该选项。

主备 RPC 切换共用本轮预算。超出配置的采集预算时返回 `BASELINE_ATTEMPT_BUDGET_EXCEEDED`，迟到的快照不得发布。恢复持久写入及已开始的提交仍保留原有的事务和租约约束。

配置预算且同链有多个 RPC 时，首次按配置顺序读取。后续利用正常读取依次尝试未采样和样本满 5 分钟的来源，无需额外探测。样本有效时优先选择预计耗时最短的来源。首次成功使用实测耗时，后续将新值与原估计各取一半。单源读取或校验失败后冷却 30 秒，其他来源不可用时仍可回退。未配置预算时保留配置顺序。

未取得耗时样本时，各来源均分剩余预算。已有样本时，为健康来源按预测耗时预留最多 20% 的额外时间，并保留回退机会。即使未采样的来源排在前面，也要给后面的健康来源留出读取时间。整体截止时间不变。

认证状态接口 `/internal/chains/{chain}/status` 的 `baseline_rpc_selection` 按配置顺序列出来源指纹、成功与失败次数、最近一次成功耗时、估计耗时（微秒）和冷却状态。计时包含快照校验、必要的祖先检查和来源 WAL 写入。整轮取消可能中断计数。`last_selected_sha256` 仅表示最近合格读取的来源，发布与就绪状态需另行核对。统计按链隔离，重启后重新采样。

`config` 只有 `config-dev.yaml`、`config-test.yaml`、`config-prod.yaml` 三个完整配置文件，不使用 manifest、配置版本、文件清单或文件摘要。`make run CONFIG=config/config-test.yaml` 可选择环境；`--check-config` 只校验所选文件，不连接数据源。

开发配置连接 Solana 官方主网 RPC 与 Pocket Network，在 finalized 账户响应的 context slot 读取区块，解码已固定程序版本的 Raydium CPMM 池。服务监听本机 8092 端口。测试配置供本地回归使用。生产模板需要填写 RPC、Kafka、控制面及认证参数，并挂载证书。 [生产连接配置](../README.md#kafka--postgresql-集成)

解析器将一次成功基线读取的调用顺序、来源标识和快照摘要写入本链的 RPC 归档。在已有归档的配置上运行下列命令，可离线复原第一个读取。省略 `--read 1` 时使用最近一次已持久确认的读取。输出是来源快照，后续发布分配的序号、代次及历史缺口由在线 journal 保存。旧归档可继续追加；只有原始响应而缺少调用顺序时，离线重放会报告 `SOURCE_WAL_BASELINE_READ_MISSING`。

```bash
./target/debug/source-evidence-rust --replay-rpc --config config/config-dev.yaml --chain solana:mainnet-beta --read 1
```

配置结构、重复键、字段取值检查仍保留。运行中使用的配置/报价上下文指纹为派生业务数据，不是配置包 SHA256 校验；公开指纹不包含 API token。

显式离线调试：

```bash
make debug-build
./target/debug/fixture-parser-rust --config config/config-test.yaml --fixtures test/fixtures
```

调试程序与正式服务二进制分离，不包含在运行镜像中；Rust 调试程序仅在启用 `debug-fixtures` feature 时构建。集成测试自行生成临时配置和凭据，并明确选择调试入口。

正式服务入口为 `cmd/chain-parser/main.rs`；测试资源统一在 `test/` 下，按 `contracts`、`fixtures`、`cmd` 分类（仅有调试程序的服务包含 `test/cmd`）。

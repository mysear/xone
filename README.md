# Xone

项目分为三个独立服务、公共协议和本地集成测试：

```text
xone/
  chain-parser-go/       Go项目：EVM解析、Pebble、当前基线、analytics Job
  chain-parser-rust/     Rust项目：Solana数据、账户屏障、RocksDB
  dex-router/            Rust项目：状态副本、数学、图、拆单、报价API
  common/                公共协议源码及 Go/Rust 生成类型
  integration/           跨服务构建、检查、联调、Compose、SQL、公共测试数据及产物
  docs/                  协议说明、配置规范、架构决策与源码来源资料
  XONE_SYSTEM_DESIGN.md   设计基线（原文保留）
  DEVELOPMENT_PROGRESS.md 功能/阶段/WP01–WP26逐项范围与进度
```

每个服务有自己的构建文件、依赖锁、环境配置、代码、测试、Dockerfile 和 README；公共协议和生成类型统一引用 `common/protoc`，服务不再携带协议副本或自行生成。构建需要保留相邻目录布局。两个 Rust 项目内部的 domain/config/observability 等实现副本仍由公共检查防止漂移。

两个解析器的正式入口统一为 `cmd/chain-parser/main.go` 或 `cmd/chain-parser/main.rs`，路由器入口为 `cmd/dex-router/main.rs`；测试资源统一为 `test/contracts`、`test/fixtures`，独立调试程序位于 `test/cmd`。Rust 库 crate 继续使用各自的 `src`。

开发环境已接入 Ethereum 与 Solana 的公开主网 RPC。离线联调可启动三个进程，消费两个解析源，执行 ExactIn 路径和拆单计算，验证重启代际和旧报价失效。`FAST` 返回 `INDICATIVE`，`VERIFIED` 和交易 build 仍受生产准入控制。详见进度文档中的 PostgreSQL／Kafka、双副本接管、生产传输和现场验收记录。

项目进度只维护 [DEVELOPMENT_PROGRESS.md](DEVELOPMENT_PROGRESS.md)，其中包含原26工作包、全部协议覆盖、功能与设计条款映射及历史实施计划。

## 验证和联调

```bash
# 每个项目均可独立运行相同入口
make -C chain-parser-go check
make -C chain-parser-rust check
make -C dex-router check

# 三进程联调：临时目录、临时凭据、临时端口；自动停止本次子进程
make -C integration fixture-test

# 公共契约副本检查和机器可读报告
make -C integration contract-test
make -C integration acceptance-report
```

跨项目构建统一由 `integration/Makefile` 调用各服务自己的 Makefile；公共测试数据和检查分别位于 `integration/test`、`integration/tools/ci`。各服务保留自己的单测数据和构建入口，构建引用相邻 common，运行不依赖 integration。

Protobuf 已接入类型生成和跨语言编码测试，当前Kafka数据通道和owner bootstrap已使用Protobuf，HTTP报价/诊断及显式HTTP开发profile使用JSON。具体消息和实现边界见 [服务通信说明](docs/TECHNICAL_REFERENCE.md#service-communication)。

本地集成测试入口为 `make -C integration test`，详见 [integration/README.md](integration/README.md)。

组合启动和 Compose 使用方法见 [integration/README.md](integration/README.md)。

需要 Go 1.26、Rust 1.90.0、Protobuf 编译器和 Python 3。Rust 工具链由各项目的 `rust-toolchain.toml` 固定。构建 Rust 服务需要 C++ 工具链、libclang、pkg-config 和 OpenSSL 开发库。单元测试与 fixture 联调在首次安装依赖后可离线运行。公开主网测试需要网络。

## 配置和安全边界

服务使用 `--config config/config-dev.yaml`、`config/config-test.yaml` 或 `config/config-prod.yaml`，每个环境文件包含全部所需配置；保留 `--check-config`。无配置包版本、文件清单、逐文件 SHA256 或开发凭据生成步骤。可选 API 认证通过 `api.auth_token` 显式配置；不配置时无需本地 token 文件。配置值仍执行字段和约束检查。

正式解析服务使用 RPC，analytics 使用 journal。合成样本与离线回放由服务内独立 `test/cmd` 调试程序提供，默认构建和运行镜像不包含调试程序。`make -C integration fixture-test` 显式构建/运行调试入口；RPC 重组测试使用正式解析器。开发配置默认连接 Ethereum 和 Solana 主网公开 RPC，读取 Uniswap V2 DAI/WETH 与 Raydium CPMM 的固定池。测试配置供本地节点与离线回归使用，生产配置需填写部署参数。

运行 `make -C integration public-rpc-owner-test` 可让正式解析器在七条 EVM 主网和 Solana 各发布一个池快照，并按块高或 slot 回读核对。较短的 `public-rpc-test` 对 Ethereum 和 Solana 启动正式解析器，对其余六条 EVM 主网直接调用合约。两种方式都使用临时状态目录。[公开 RPC 和目标池](integration/config/chain-targets.json) · [复验命令与口径](integration/README.md)

公共协议变更运行 `make -C common/protoc generate`，用 `make -C common/protoc check` 检查两种语言生成物；普通服务构建不需要生成工具。Docker 使用 xone 根目录作为 context，例如 `docker build -f chain-parser-go/Dockerfile .`。


## Kafka / PostgreSQL 集成

三服务可显式配置 `journal.transport=kafka`：解析器使用PG租约和稳定transactional.id，提交prepared→Kafka事务→KV；计算副本取owner完整当前checkpoint+cursor后消费read_committed有界尾窗。开发release为`xone-dev-20261025-r2`，具体条款和未完成项见[第7章核对](DEVELOPMENT_PROGRESS.md#design-traceability)。

```bash
make -C integration journal-integration-test
make -C integration kafka-smoke-test
```

这些目标需要独立的本地PostgreSQL工具、Java及Kafka发行包；测试只绑定loopback，并使用专用临时数据库和topic。当前主机工具位置记录在integration/tools/acceptance/infrastructure.py，其他环境需显式调整工具路径。测试会关闭本次创建的进程，不使用已有开发数据库。

解析器生产 PostgreSQL 配置使用 `control.backend=postgres` 和 `control.allow_plaintext_development=false`。`control.dsn_file` 指向仅服务账户可读的 DSN 文件。DSN 使用显式主机、端口和数据库，并声明 `sslmode=verify-full`、`sslrootcert`、`sslcert` 和 `sslkey`。相对证书路径以 DSN 文件所在目录解析。PostgreSQL 为两个 owner 各配置独立客户端身份和授权。

生产 Kafka 配置使用 `journal.kafka.security_protocol=SSL` 和 `journal.kafka.allow_plaintext_development=false`。在 `tls_ca_file`、`tls_cert_file`、`tls_key_file` 填写挂载的 PEM 路径，相对路径以服务配置目录解析。Broker 的引导与广播 DNS 名须匹配证书 SAN，监听器须强制验证客户端证书，并按身份限制 topic 和事务 ID。Router 使用只读身份。开发 PostgreSQL 使用显式 `sslmode=disable`，Kafka 使用 `PLAINTEXT`，各自须启用 `allow_plaintext_development`。 [生产连接本地复验](integration/README.md#生产连接本地复验)

部署备用 Parser 时，为各实例使用独立的 `control.instance_id`、`journal.kafka.replica_id` 和 `state.path`，链及 owner assignment 与当前主实例一致。未取得租约的备用实例从当前链的 Kafka 分区读取已提交单元，并在自己的 KV 维护单元及游标。Rust Parser 的 Kafka 读权限包含 `xone-parser-standby.` 消费组前缀。日志 `standby_checkpoint_applied` 记录新持久游标，`standby_checkpoint_resumed` 记录重启后重新核对旧游标的结果。接管时仍须取得新租约、建立 Kafka 写者隔离并校验当前基线，之后才能返回当前状态。 [本地复验](integration/README.md#备用-parser-持久跟读复验)

晋升实例在 Kafka 写者隔离生效后，可以从本地镜像中已记录的完整单元开始核验。只有 Kafka 回读的单元内容、游标和配置身份通过核对，且本次已提交的后续记录均校验通过，才从该位置建立日志下界。镜像过期、被裁剪、缺失或有待核对的写事务时，按原有界窗口复验 Kafka。随后由当前可信数据源建立新基线。

解析器的私有 HTTP 状态入口通过 `api.tls` 启用 mTLS。`ca_file` 指定信任的客户端 CA，`cert_file` 和 `key_file` 指定本机服务端证书及私钥。将入口部署在私有网络并为 `/internal/` 配置 `api.auth_token`。Router 从 `journal.source_tls` 加载 Parser 服务端 CA 与专用客户端证书及私钥。`journal.source_urls` 使用与证书匹配的 HTTPS 地址，`journal.source_auth_tokens` 按每个完整地址分别配置令牌。两处 TLS 字段使用相同的文件名，路径相对于各自配置文件。 [HTTP 状态链路复验](integration/README.md#生产连接本地复验)

Parser 的 gRPC `StateControl` 通过 `api.state_control_listen` 开启，沿用 `api.tls` 和 Bearer，提供水位、检查点和池范围任务。示例监听回环地址，跨容器或跨主机部署需改为实际私网接口，并让 Router 通过匹配服务端证书 SAN 的地址访问。`journal.state_control_sources` 将每个 owner HTTPS 基地址映射到独立的 HTTPS gRPC 地址。已配置映射的直接 owner 检查点通过 gRPC 获取，后续继续校验 Kafka 游标和所有权。已保留的本地、对象存储和同行恢复路径仍可使用。 [跨语言契约](common/protoc/proto/dex/v1/state_control.proto)

Router 通过 `api.checkpoint_peer` 发布同行检查点，配置独立的私网 `listen`、`tls` 和 `auth_token`。备用 Router 在 `journal.checkpoint_peer_urls` 登记同行 HTTPS 基地址，在 `journal.checkpoint_peer_tls` 配置同行 CA 和客户端证书，在 `journal.checkpoint_peer_auth_tokens` 按完整基地址配置令牌。证书文件字段与 Parser 状态入口相同。Kafka SSL 配置只允许安全同行通道。Router 从同行读取引用和游标，再从 Kafka 核验完整提交并追到当前水位。Kafka ACL 需授予 Router 读取配置主题和 `quote.peer-checkpoint` 消费组的权限，已有 `quote.` 前缀授权时覆盖此组。


限定V2 Swap事实与隔离analytics Job现按§7.9.7/§16接入同一journal，使用`service.role=analytics`、`service.mode=journal`和独立配置/state目录；完整契约、运行要求、watermark/删除修订及剩余范围见[规范化事实与分析Job](docs/TECHNICAL_REFERENCE.md#normalized-facts-and-analytics)。当前仍无ClickHouse发布或正式分析API。

路由器访问受保护的解析器时，在 `journal.source_auth_tokens` 中按 owner HTTP 基地址配置上游 token；它与路由器自身的 `api.auth_token` 独立。未配置的上游请求不发送 Authorization。集成工具会显式填入本次临时凭据。

## 查看单链恢复进度

三个服务通过 `/metrics` 按 `chain` 区分恢复进度。Go 解析器可在 `/internal/chains/{chain}/source-status` 查看 `recovery`，Solana 解析器与 Router 使用 `/internal/chains/{chain}/status`。内部接口按部署配置鉴权。状态接口用毫秒，Prometheus 用秒。

| 指标 | 含义 |
| --- | --- |
| `xone_startup_to_live_subscription_seconds` | 解析器本次启动到首次确认订阅的耗时。仅轮询或尚未成功订阅时没有该值。 |
| `xone_live_buffer_overflow_total` | Go 的 WebSocket 提示队列溢出次数，或 Solana 实时流缓冲及 WAL 容量超限次数。正常轮转不计入。 |
| `xone_first_qualified_snapshot_seconds` | 本实例首次取得合格快照或可报价视图的耗时。 |
| `xone_configured_scope_pool_count` | 该服务为此链配置的静态目标池数量。 |
| `xone_startup_to_target_scope_ready_seconds` | 首次同时覆盖全部目标池 ID 的耗时。没有静态目标或尚未达标时省略。 |
| `xone_active_scope_pool_count` | 当前本地可用的物理池数。Router 只计算具有可搜索方向的池，每池只计一次。 |
| `xone_online_generation`、`xone_online_state_age_seconds` | 当前可用快照的代次及距区块或 Bank 时间的时长。 |
| `xone_baseline_source_info{chain,source}` | 当前合格范围的恢复来源，值为 1。 |
| `xone_baseline_age_seconds` | 当前时间距恢复基线锚点的时长。后续普通区块推进在线状态，基线时间保持原值。 |
| `xone_bounded_tail_bytes` | 从基线锚点对齐到恢复边界所处理的增量字节数。同锚点恢复为 0，排除基线本身和后台历史下载。 |
| `xone_startup_to_first_verified_quote_seconds` | Router 首次成功返回 VERIFIED 报价的耗时。 |

恢复状态中的 `baseline_source`、`baseline_age_ms` 和 `bounded_tail_bytes` 对应当前合格范围。Solana 复用上一份已认证 Bank 时统计同一会话内两个游标之间投影的 Protobuf 载荷。Router 对齐 Kafka 时统计收到并校验的帧载荷，包括分片。对齐期间若提交新基线或完成重组，则从新锚点重新计数。恢复结束后普通区块不再增加该值。没有可核对的来源或字节数时省略相应字段。

首次达标记录保留到进程退出。判断当前是否可服务时，请同时核对当前池数、状态年龄和链就绪结果。动态目录可能带来额外的池，两边数量相同也不能证明目标池齐全。解析器和 Router 的范围分别统计，解析器已发布的池仍需经过 Router 本地准入。

## 优先区块解析与兑换量：标准V3有界报价

Go解析器现可在同一blockHash下验证标准Uniswap V3的runtime code SHA256、factory/token/fee、slot0/liquidity、连续bitmap及每个initialized tick；Rust计算器使用独立V3整数内核，支持双方向、跨tick和空流动性段。证明范围之外拒绝计算完整结果，不套V2公式。

混合V2/V3路径、共享V3物理池顺序重算和有限容量拆单已经接入。参考固定官方SDK 3.10.0的264项数学差分，另有共享池/候选发现回归及真实专用PG/Kafka双副本进程场景。详见[配置、边界与验证范围](docs/TECHNICAL_REFERENCE.md#uniswap-v3-bounded-quotes)。

专项命令为 `make -C integration v3-quote-test`；差分用例为 `v3-differential-test`。当前仍为支持域内的INDICATIVE报价，V3 calldata/独立执行余额差、真实链验收及更多协议不在本地通过声明中。数据分析保持低优先级。


多DEX/不同版本覆盖以[协议版本矩阵](DEVELOPMENT_PROGRESS.md#protocol-coverage)为准，检查脚本直接读取同一文档中的普通进度表。新增Pancake V1/V2/V3、Sushi V2的限定标准版本profile，包括同blockHash code/factory/费用/layout解析与独立参考金额测试。未知版本不会套用通用V2/V3公式；Pancake V3非零LM回调首批明确拒绝。专项运行 `make -C integration multidex-quote-test`，当前仍为本地支持域INDICATIVE，不表示全部链/DEX/版本或生产已完成。

# dex-router — Rust兑换量计算服务

独立状态副本/不可变池图视图、V2精确整数数学、范围内路径搜索、最多两路共享池重算、计划hash、鉴权/配额/期限/证据API。当前仅提供INDICATIVE。

公共协议及 Go/Rust 生成类型统一位于相邻的 `../common/protoc`，服务构建只使用生成类型。`test/contracts` 仅保留本服务使用的测试向量；合成样本位于 `test/fixtures`，正式启动入口只使用 RPC / journal，不读取调试样本。

```bash
make check
make check-config
make run
# 或者
./target/debug/dex-router --config config/config-dev.yaml
```

Make会使用本项目锁文件。`make check`包含格式、静态检查、测试、契约和二进制构建；Go包含race检测。RocksDB需要C++与libclang；Rust固定1.90.0。配置校验失败在外部写入前终止；配置了 API 认证时，显式 token 至少24字符。PG DSN等部署凭据仍保留文件引用。

## 接口

公开诊断：GET /health/live、/health/startup、/health/ready、/metrics。配置了 `api.auth_token` 时，内部接口要求 Authorization: Bearer 凭据。可选凭据通过 `api.auth_token` 显式配置；为空时不启用该认证，不生成开发凭据文件。

POST /v1/quote 接收camelCase字段：chainKey、kind=EXACT_IN、sellToken、buyToken、sellAmount（字符串）、caller、recipient、slippageBps、verification=FAST。响应包含quoteId、SnapshotRef、QuoteView/图/策略版本、整数输入输出/退款、路线及质量范围。

`POST /v1/quote` 和 `POST /v1/quote-exact-out` 的 `FAST` 请求可同时省略 `caller` 和 `recipient`。此时返回 `estimateOnly: true`、`verification.level: INDICATIVE`、整数兑换量和快照路线，交易准备和构建使用带双地址报价返回的 `quoteId`。估算的 `quality` 包含候选池、排除池及原因。`historyIndependent` 标明当前快照可独立报价，`historyGaps` 列出该快照记录的历史缺口。

Solana 的 finalized RPC 快照会保留已记录的停机缺口。历史交易回补的实时进度由 Parser 的 `history-status` 接口提供。

新报价计算中若恰遇正常快照前进，Router 可在原请求期限内用新视图完整重算一次。重算需要相同的链、解析权威、writer epoch、canonical epoch、池范围和适配器版本，并核对区块和日志水位前进。相邻区块还须核对父哈希。回滚、下线及权威切换沿用原拒绝语义。`/metrics` 的 `xone_quote_refresh_retries_total` 统计触发的重算次数。

VERIFIED返回INDEPENDENT_SIMULATION_UNAVAILABLE（422）；POST /v1/quotes/{id}/build在先校验有效期/重组后拒绝缺少独立仿真的计划。GET /internal/quotes/{id}/evidence可查看计划与版本证据。不能将该接口用于真实资金可执行报价。

配置标准 V2 共享后缀执行器时，`POST /v1/quotes/{id}/build` 可接收报价 `quality.sharedSuffix.candidateHash` 对应的 `sharedSuffixCandidateHash`。服务按报价快照重放选中的 ExactIn 或 ExactOut 候选，校验授权和成交后返回绑定报价、候选、仿真证据和 calldata 的未签名交易模板。模板的权威为 `PROVIDED_LOCAL_STATE`，`ready` 和 `verified` 均为 `false`。

内部状态源由本项目配置的journal.source_urls指定。开发源使用同一个内部测试凭据；生产多租户/隔离凭据和Kafka尚未接通。跨项目联调工具会自动生成临时凭据。

配置历史 OP 仿真、授权原生币估值和至少两个候选的比较预算后，先用 `POST /v1/quotes/{id}/simulate` 的 `signedOpTransaction` 为各候选保存同一快照的签名仿真结果，再调用 `POST /v1/quotes/{id}/compare-signed-op`，请求体为 `{"alternateQuoteIds":["<其他报价 ID>"]}`。各报价须有相同的调用方、收款方、买卖币、滑点和订单金额约束。结果返回 `preferredQuoteId`、逐候选费用、交易与回执摘要及 `comparisonHash`。范围为请求列出的本地已签名交易的链费，授权或资金准备等额外操作另行评估。

## 范围与证据

完整功能与未完成条件记录于上层 DEVELOPMENT_PROGRESS.md（唯一项目进度记录）。HTTP日志、重启和合成数据只能证明本地实现，不能替代Kafka事务、PG租约、真实链/协议数学、独立执行、多区HA及容量验收。

## 已接通的Kafka开发通道

配置完整的`control`与`journal.kafka`字段后，可选择`journal.transport=kafka`。两个解析器使用PG租约和Kafka stable transactional.id；本地prepared不可见，Kafka COMMIT成功后原子保存state/seq/cursor。路由器取owner `/internal/chains/{chain}/bootstrap` 的同批snapshot/cursor，使用独立replica identity读取完整固定分区，禁自动offset提交。超出有界尾窗时重新恢复当前checkpoint。

当前仅显式开发明文profile已验证；生产TLS/SASL、真实ISR/多区故障和完整reorg协议仍未验收。第7章逐条实现核对及专用基础设施报告位于上层docs/requirements与integration/artifacts/local。`VERIFIED`仍需独立执行后端，不因Kafka接通而开放。

## 环境配置与调试

`config` 只有 `config-dev.yaml`、`config-test.yaml`、`config-prod.yaml` 三个完整配置文件，不使用 manifest、配置版本、文件清单或文件摘要。`make run CONFIG=config/config-test.yaml` 可选择环境；`--check-config` 只校验所选文件，不连接数据源。

开发配置通过本机 8091、8092 端口的解析器消费 evm:1 与 solana:mainnet-beta 快照。两个解析器各自连接主网公开 RPC。测试配置供本地回归使用。生产文件是部署模板：需要填写真实 RPC、Kafka、控制面及认证参数。当前生产 TLS/SASL 能力仍受既有实现范围限制，生产模板缺少部署参数时校验失败。

配置结构、重复键、字段取值检查仍保留。运行中使用的配置/报价上下文指纹为派生业务数据，不是配置包 SHA256 校验；公开指纹不包含 API token。

路由器访问受保护的解析器时，在 `journal.source_auth_tokens` 中按 owner HTTP 基地址配置上游 token；它与路由器自身的 `api.auth_token` 独立。未配置的上游请求不发送 Authorization。集成工具会显式填入本次临时凭据。

正式服务入口为 `cmd/dex-router/main.rs`；测试资源统一在 `test/` 下，按 `contracts`、`fixtures`、`cmd` 分类（仅有调试程序的服务包含 `test/cmd`）。


## 前端能力与只读执行准备

`GET /v1/quote-options`返回当前可报价图、池、交易方向、ExactIn/ExactOut能力及不可用原因。`POST /v1/quotes/{id}/prepare`为限定Meteora单池模板检查已有执行账户并生成待签名Solana交易；RPC仅取本服务配置，不接受请求指定节点。该入口不签名、不广播，缺失账户返回blockers，仍需独立模拟。

前端目录位于根目录`frontend/`。`api.cors_allowed_origins`允许明确的HTTP(S) origin；缺省只允许本机5173端口。完整限制和测试方式见`../frontend/README.md`。

`/prepare`现在接受`createDestinationAta`和`simulate`可选布尔字段。前者只为缺失的规范经典SPL收款ATA加入幂等创建指令，后者执行只读RPC模拟并核对实际收付；租金和网络费分开计入payer资金要求。模拟成功为`RPC_SIMULATED`，不扩大VERIFIED或公开build准入；仍不签名或广播。

`/prepare`新增可选`wrapSourceSol`，仅对Meteora输入WSOL模板生效：按最大输入与现有WSOL余额差额准备System transfer/SyncNative，必要时创建规范输入ATA。租金/fee/包装金额分别报告并校验总SOL支出；余额仍保留为WSOL，不隐式关闭或退款。QuoteRequest仍使用WSOL，不向报价图中加入隐式SOL边。

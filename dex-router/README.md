# dex-router — Rust兑换量计算服务

服务基于独立状态副本和不可变池图进行路径搜索、整数兑换量计算及共享池拆单重算。报价包含计划哈希和有效期。验证能力取决于当前链、协议及仿真环境。

公共协议及 Go/Rust 生成类型统一位于相邻的 `../common/protoc`，服务构建只使用生成类型。`test/contracts` 仅保留本服务使用的测试向量；合成样本位于 `test/fixtures`，正式启动入口只使用 RPC / journal，不读取调试样本。

```bash
make check
make check-config
make run
# 或者
./target/debug/dex-router --config config/config-dev.yaml
```

Make会使用本项目锁文件。`make check`包含格式、静态检查、测试、契约和二进制构建；Go包含race检测。RocksDB需要C++与libclang；Rust固定1.90.0。配置校验失败在外部写入前终止；配置了 API 认证时，显式 token 至少24字符。PG DSN等部署凭据仍保留文件引用。

在支持的目标平台上，`dex-router` 主程序和同一可执行文件启动的仿真 worker 均使用 jemalloc 作为 Rust 全局分配器。MSVC、WebAssembly、Fuchsia 和 Redox 目标保留默认分配器，库 crate 不指定全局分配器。

## 接口

公开诊断：GET /health/live、/health/startup、/health/ready、/metrics。配置了 `api.auth_token` 时，内部接口要求 Authorization: Bearer 凭据。可选凭据通过 `api.auth_token` 显式配置；为空时不启用该认证，不生成开发凭据文件。

### 请求交易报价

核对两份报价能否复用时，先按 `quoteViewId` 对齐快照，再核对 `engineVersion`、`economicPolicyHash` 和 `searchPolicyHash`。同一快照可以在不同策略下计算。`graphVersion` 是本地副本的图版本，不能单独用来判断两个副本采用了相同策略。请求内容、有效期和当前链状态仍须分别核验。

Router 的经济策略摘要包含 `routing`、`simulation`、`chains` 和 `api.quote_timeout_ms`。调整报价总时限会改变搜索预算和经济策略摘要。升级到包含该字段的版本后，应重新报价并生成计划。解析服务的经济摘要不受这项变更影响。

`POST /v1/quotes` 要求 `chainKey`、`sellToken`、`buyToken`、`caller`、`recipient`、`slippageBps`、`mode` 和 `verification`。EVM 双地址使用非零小写十六进制地址。可通过 `statePolicy` 指定状态新鲜度，通过 `constraints` 限制跳数和来源。所有金额均为最小单位的十进制字符串。

| mode | 必填金额 | 计算目标 |
| --- | --- | --- |
| `EXACT_IN` | `sellAmount` | 在给定卖出量下比较买入量 |
| `EXACT_OUT` | `buyAmount`、`maxSellAmount` | 在卖出上限内满足目标买入量 |

`verification` 必须显式传入。`FAST` 返回 `verification.level=INDICATIVE`。`VERIFIED` 需要独立验证成功，并返回计划哈希、仿真器版本及证据 ID。验证不可用时请求失败。报价成功后仍须在构建或准备时检查状态、执行上下文和有效期。

响应中的 `kind` 对应请求的 `mode`。旧接口仍接收 `kind`，使用相同的报价引擎、缓存和限流。新入口拒绝 `kind`、混用两种模式的金额及重复字段。缺少双地址时返回 400 `QUOTE_ADDRESSES_REQUIRED`。

`POST /v1/quote` 和 `POST /v1/quote-exact-out` 的 `FAST` 请求可同时省略 `caller` 和 `recipient`。此时返回 `estimateOnly: true`、`verification.level: INDICATIVE`、整数兑换量和快照路线，交易准备和构建使用带双地址报价返回的 `quoteId`。估算的 `quality` 包含候选池、排除池及原因。`historyIndependent` 标明当前快照可独立报价，`historyGaps` 列出该快照记录的历史缺口。

在 Base 的 Aerodrome V2 和 OP 的 Velodrome V2，带 `caller` 和 `recipient` 的 ExactOut 报价可比较波动池的直连、多跳和有序拆单。每个池都需要同一快照下两侧代币的实测余额。每条路线最多 8 跳，受配置进一步限制，路线内代币和池均不可重复。同一拆单中的波动池必须来自同一工厂，部署信息一致，直连分支也要提供工厂和实现合约的身份信息。

路由按 `routes` 顺序处理每条路线，先从该路线的目标买入量逐跳倒推输入，再正向更新扣费后的余额和储备量。多条路线经过同一池时，后续路线从更新后的状态计算，避免重复计入初始余额与储备量的差额。`quality.pathPolicy` 中对应协议的值在拆单时为 `ORDERED_SINGLE_FACTORY_OBSERVED_BALANCES`，单路多跳为 `SIMPLE_PATH_SINGLE_FACTORY_OBSERVED_BALANCES`，直连为 `SINGLE_POOL_OBSERVED_BALANCES`。该范围仅覆盖报价和计划校验，不包含签名和广播。

在 BSC，Pancake V2 的双地址 ExactOut 报价可比较同一工厂的直连、多跳和有序拆单。每一跳都要有完整的交换状态，且区块高度、区块哈希和时间戳必须一致。按 Pancake Router 的整数规则从目标输出逐跳反推输入，再用池的实测余额检查每次交换。每条路径最多 8 跳，受路由配置进一步限制，路径内禁止重复代币和重复池。

仅选用 Pancake V2 拆单时，`quality.pathPolicy["pancake-v2"]` 为 `BSC_ORDERED_SINGLE_FACTORY_COMPLETE_SWAP_PATHS`。按返回的 `routes` 顺序成交，后续路线使用前序交换更新后的共享池余额和储备量。各路线的买入量之和等于目标量，所需输入之和不得超过 `maxSellAmount`。`unusedInputBudget` 表示尚未使用的输入额度。拆单不得重复同一路径。

### 区分成交金额与费用调整后的金额

报价按最终选中的计划披露费用。费用覆盖不完整时，ExactIn 的 `netBuyAmountEstimate` 或 ExactOut 的 `netSellAmountEstimate` 为 `null`，顶层 `unavailableReason` 给出原因。无地址估算返回 `AMOUNT_ESTIMATE_ONLY`。只有部分费用可计价时，`COMPLETE_CHAIN_COST_COVERAGE_UNAVAILABLE` 和 `feeAdjustedAmount` 可以同时出现。

| 模式 | `baseAtoms` | `feeAdjustedAmount.token` | `signedAmountAtoms` |
| --- | --- | --- | --- |
| ExactIn | `grossBuyAmount` | 买入币 | 基准金额减去已知费用 |
| ExactOut | `consumedIn` | 卖出币 | 基准金额加上已知费用 |

`feeAtoms` 是以该币最小单位表示的已知网络费。所有金额均用十进制字符串表示。若 ExactIn 预计收款 90，已知费用折合 100，则 `signedAmountAtoms` 为 `"-10"`。该值用于经济比较，不改变实际收款、卖出上限或滑点保护。不要再扣除已计入兑换结果的协议费用，也不要把包装本金、租金押金或最高费用预留算成实际费用。

`chainFeeCompleteness` 标明费用覆盖范围，`rankingApplied` 标明该费用是否参与选路。`valuationTimestampMs` 表示折算时点，原币同单位计算时为 `null`。没有可信的目标币折算依据时，`feeAdjustedAmount` 为 `null`。可在 `costs` 查看已有的原币费用与证据。独立仿真成功本身不能证明费用覆盖完整。

### 主搜索截断后的补充路线

`quote-search-policy/223` 使用正向 `FORWARD_TOKEN_BEAM_V47` 和反向 `REVERSE_TOKEN_BEAM_V72`。主搜索用完展开或评估预算、舍弃标签或截断候选时，如果允许至少两跳且未指定 `maxPoolsPerHop`，搜索会在主候选和种子确定后，用独立额度寻找更优整单路线。主搜索没有找到路线时，补充搜索也可以给出第一条可行路线。

补充搜索按代币计算到终点的最短跳数。广度优先搜索触限时保留距离未知的分支。每层按代币对轮流取池，用新增一跳的报价排序，再对排在前面的完整路径逐条复算。只追加通过复算、与已有候选不同且优于原有最佳整单的路径。ExactIn 比较收款量，ExactOut 比较可负担的投入量。单跳分数不作为成交金额，也不证明全局最优。

`searchPolicyLimits.supplement` 披露每层每个代币的标签上限、广度优先搜索边数、单跳定价次数、整条路径复算次数和追加条数上限。这些参数参与 `searchPolicyHash`。已有可行整单时，补充最多使用剩余可选时间的四分之一，并在候选截止已过时保留请求剩余时间的八分之一。`requestRemainingTimeDivisor` 披露后者的时间除数。tick 和 bin 只使用候选阶段的余额。

`quality.candidateSearch.supplement` 中的 `ran` 表示是否运行，`bfsEdges`、`prices`、`verifications`、`added` 和 `traversalConsumed` 分别记录边检查、单跳定价、整单复算、追加条数和遍历步数，各项 `LimitHit` 及 `deadlineHit` 说明触限情况。`retainedPaths` 包含追加路线，减去 `added` 后的主候选数才受 `maxCandidates` 限制。主搜索的计数、`priced_seed` 和 `split_seed` 下标保持不变。

### 核对裁剪候选前的费用比较

策略 `quote-search-policy/223` 在有地址报价的候选路径或每跳池数即将超限时，对同一快照下能独立完成整单的路径尝试比较执行费用。候选先按毛额排序，只对毛额最好的前若干条路径计费，数量受模拟预算限制，其余路径沿用毛额排序。ExactIn 取买入量减费用后的最大值，ExactOut 取卖出量加费用后的最小值。费用用目标币的最小单位比较，不改变兑换数量、滑点或最大卖出量。拆单所需的容量路径仍受保护。

`searchPolicyLimits.splitEvaluationPolicy` 升至 `RESERVE_GRID_AND_OFF_GRID_EVALUATIONS_V39`，参与 `searchPolicyHash` 计算。对符合条件的 EVM ExactOut FAST 共享池等分拆单，两个执行顺序分别重放，优先对所需输入较少的方案计费。若其含费输入严格低于另一方案的零费用输入，可省去后者的普通费用仿真。两个顺序仍计入网格求值次数，共享路径继续独立比较。超出模拟预算时披露 `PROBE_PLAN_LIMIT` 并保留已应用的扣费目标，超过 32 条完整路线时另披露 `pathLimitHit` 和 `FEE_PROBE_PATH_LIMIT`。超时披露 `PROBE_DEADLINE` 并保持可重试。外层策略版本为 `quote-search-policy/223`，复核新旧报价时应比较完整策略摘要。

在 `quality.candidateSearch.executionFeePruning` 中，`reason` 为 `ALL_FULL_PATHS_PRICED` 表示该组完整路径均已计价。`observations` 按计划哈希列出费用，`simulationAttempts` 计入已有的仿真总预算。最终方案的费用依据仍见 `quality.costRanking` 和 `costs`，不能将预估费用再次扣除。

当 EVM 单路径预估至少能覆盖两条路径时，`singleRouteCostSeedOrder` 为 `ALL_FULL_PATHS_PRICED_NET_LEADER_FIRST_ELSE_GROSS_THEN_FUNDABLE_DIRECT`。这要求不拆单时至少允许 4 次候选仿真，允许两路拆单时至少 5 次。只有费用完整可比时才优先复算保留路径中扣费后最优的整单路径。即使只剩一次评估，也必须重新通过计划校验。预估不完整时沿用原毛额与直达路径顺序。新旧顺序参与搜索策略摘要计算。

直接调用 Rust 优化器时，`CandidateChecks.priced_seed` 接收同一次搜索结果的候选下标。使用 `SearchResult` 或 `ExactOutSearchResult` 的同名字段，未预估费用或对候选重新排序时传 `None`。

比较范围限于 2 至 32 条去重后的完整路径，还要满足本地 EVM 执行能力、同一价格依据、仿真次数与时间限制。若有一条无法计价，保留原有排序。临时失败或超时时，`retryable` 为真，后续请求不会复用本次报价。预估次数不足和预估超时分别在 `quality.budgetReasons` 中列为 `SIMULATION_LIMIT` 和 `SIMULATION_DEADLINE`。无地址估算、Solana 报价和仅有签名前费用预留的 OP 链路径不使用这项 EVM 费用比较。

ExactIn 的费用目标是 `MAXIMUM_OUTPUT_MINUS_CANDIDATE_COST`，ExactOut 的费用目标是 `MINIMUM_INPUT_PLUS_CANDIDATE_COST`。任何候选费用不可得都会回退到相应毛额目标，并将 `costAdjustmentApplied` 置为 `false`，不能标为净额最优。免地址估算不启动费用探测，使用 `AMOUNT_ESTIMATE_ONLY`，净额估算字段保持 `null`。

`searchPolicyLimits` 披露去重整单路径上限 `maxFeeProbePaths=32`、仿真次数除数 `feeProbePlanDivisor=2` 和时间除数 `feeProbeTimeDivisor=4`。发现第 33 条不同的完整路径后继续扫描并保留毛额最好的 32 条，费用回调仍只调用一次且最多收到 32 条。`paths=33`、`pathsLowerBound=true` 表示至少有 33 条。成功时可同时应用扣费目标并披露 `pathLimitHit=true` 与 `FEE_PROBE_PATH_LIMIT`，预算不足时披露 `PROBE_PLAN_LIMIT`，超时披露 `PROBE_DEADLINE` 并保持可重试。没有可比模型时仍显示 `NO_COMPARABLE_EXECUTION_MODEL`，不会因此增加预算原因。

候选名额足够时，保留整单兜底、拆单种子和费用最优路径后，仍为可完成整单的直达路径留位。独立网格最多处理 `maxIndependentGridParts=32` 份，最低评估次数 `minIndependentGridEvaluations=3`。完整网格需要准入检查时，按 `independentGridAdmissionEvaluationDivisor=2` 预留至少 6 次评估。这些限制只针对该网格算法。

从 `quote-search-policy/211` 起，双向搜索 为稳定曲线池和连接多个币种的中间币保留候选。中间币以同一快照中有可用出边的不同目标币种数衡量，阈值为 `searchPolicyLimits.minIntermediateDegree=3`。同一币对有多个池只算一次。该指标用于候选选择，不能证明成交量、流动性或价格可靠性。名额不足时仍遵守请求预算。

`quote-search-policy/212` 使用正向 V44 和反向 V69。允许拆单且最终候选需要裁剪时，检查整单路径中可共用首段或尾段的 `uniswap-v2-complete` 路线。共享边必须是同一物理池、同一方向。先保护已有的整单兜底、费用优选、容量、直达、稳定池和高连接中间币，再利用剩余名额保留共享路线。即使整单兜底是直达路径，也可以保留另一对共享路线。最终金额仍须按物理池的实际执行顺序复算。

`quote-search-policy/213` 沿用上述候选规则。ExactIn 完成网格和局部搜索后，若恰有三条可拆路径、允许三路执行、至少两条共享池、输入不超过 128 个原子单位，且有序整数分配数超过 4,096，优化器会在剩余预算中补试两种分配。第一种尽量均分，第二种给两路各分配输入的四分之一向下取整再加一，第三路取得余量。轮换余量位置和物理执行顺序，最多生成 36 个方案。每个新方案逐跳更新池状态，受原有评估次数和时间限制。参数见 `searchPolicyLimits.exactInSharedTripleRefinement`。该搜索不保证全局最优。

`quote-search-policy/214` 保留上述 ExactIn 提案的顺序，在相同三路共享池条件下为 ExactIn 和 ExactOut 增加整数搜索。以指定数量的三分之一取最近整数为中心，前两份分别向两侧最多调整 3 个原子单位，第三份取余量。先试较小的调整，逐个检查六种执行顺序，跳过非正数、已有网格和重复分配。每个兼容结算分组最多新增 7 × 7 × 6 = 294 个候选。所有分组共用请求剩余的评估次数和时间，参数见 `searchPolicyLimits.sharedTripleNeighborhood`。该范围未覆盖所有两路和三路分配。

`quote-search-policy/215` 在上述候选之后增加共享池储备估算。只考虑三条由标准 `uniswap-v2-complete` 池组成的路径，每条 2 至 3 跳，共用同方向的首池或尾池，其他池互不重叠。先评估全部兼容分组的原有候选，再按分组顺序检查剩余预算。若仍有至少 6 次评估额度，每个兼容结算分组按六种执行顺序分别预选。估算时，将先前经过共享池的指定侧数量合并成一笔，估计当前储备。合并会改变整数舍入，最终报价必须按实际顺序逐跳重算。每组最多估算 48,006 种分配，每个顺序最多选出一个候选，去重后按请求预算评估，参数见 `searchPolicyLimits.sharedTripleReserveSeeds`。预选也受请求时限约束。

`quote-search-policy/216` 使用正向 V45 和反向 V70。满足上述三条共享路径条件且开始预选时至少剩余 12 次评估额度，才会为 ExactIn 和 ExactOut 在三路候选之后追加两路候选。从三条路径中取两条，六种执行顺序各自检查全部正整数拆分。每组最多估算 762 种分配，每种顺序最多选一个候选。去重后按剩余预算逐跳复算，参数见 `searchPolicyLimits.sharedPairReserveSeeds`。预选不提高请求的评估上限。

`quote-search-policy/217` 为共享前缀或后缀的三条互斥分支增加整数预选。分支均须使用完整 Uniswap V2 池，每条最多两跳。ExactIn 按分支输入总量、ExactOut 按分支输出总量分配，上限为 128 个原子单位。预算允许时，固定分支顺序，最多估算 8,001 种正整数分配，选出至多一个方案逐跳复算。复算占用原有的分支评估额度，参数见 `searchPolicyLimits.sharedV2BranchTripleSeed`。该比较只覆盖当前分支组合。

`quote-search-policy/218` 单独设置 ExactOut 的分支输出总量上限。共享后缀需要的中间币可能超过最终买入量。以 `sharedV2BranchTripleSeed.maxExactOutAtoms` 和 `maxExactOutEstimates` 为准，最多分配 512 个分支输出原子单位，估算 130,305 种正整数分配。ExactIn 继续使用原有的 128 和 8,001 上限，两种方向都只追加至多一次完整复算，共用原有时间和分支评估预算。

`quote-search-policy/222` 按同一路径前缀下的物理池标识计算每跳池数。多资产池既能直达目标，又能通向其他中间币时，这些方向共用一个池名额。反向搜索按同样规则处理。候选数、扩展次数和跳数限制继续生效。该计数规则见 `searchPolicyLimits.multiAssetPoolSlotPolicy`。

ExactIn 和 ExactOut 拆单时，若一条路径因金额限制在某个池报价失败，而另一条已报价成功的路径反向经过同一池，搜索可将失败路径保留为延迟候选。延迟候选不占普通候选名额，只能在先行路径更新池状态后通过顺序回放参与拆单，不能单独用于整单报价。

`searchPolicyLimits.candidateSimulationBudgetScope` 标识单次请求跨快照重算的费用预算。普通候选与共享候选共用仿真次数上限，OP 签名前费用估算独立计数。已消耗的次数不会随快照刷新清零，新快照的计价仍须重新取得依据。

刷新前已消耗额度时，返回值 `quality.costRanking.requestAttempts` 记录刷新前累计的 `previousSimulationPlans`、`previousOpTemplates` 和请求结束时累计的 `simulationPlans`、`opTemplates`。`reused=true` 表示复用其他计算的结果，此时当前请求不再扣费。原有的单快照计数仍描述生成该报价所做的工作。

可在 `dex-router` 目录运行以下测试。默认对 38 至 80 个原子单位逐一复算七池三路双向报价。可用 `XONE_THREE_SWEEP_MIN` 和 `XONE_THREE_SWEEP_MAX` 指定 38 至 128 内的闭区间。前 43 个金额要求达到样本穷举最优，后续金额逐笔核对差距与披露。设置 `XONE_THREE_SWEEP_OUTPUT` 可将快照、请求、报价、穷举最优和实际值保存到新文件。此测试放宽了请求时限，用于核对金额和披露。

```sh
cargo +1.90.0 test --offline --locked -p xone-quote-api --test search_policy three_branch_integer_quality_sweep -- --ignored --nocapture
```

使用下列命令按设计 §2.5 草案单独测量七池 FAST 报价。运行时避免其他压测或编译任务。输出文件须尚不存在。

```sh
XONE_THREE_PERF_OUTPUT="$PWD/three-perf.json" cargo +1.90.0 test --release --offline --locked \
  -p xone-quote-api --test search_policy three_branch_release_performance -- --ignored --nocapture
```

非对称储备另测相对价格偏移、深浅池混合、共享池流动性受限三组。每组 9 个金额，双向 ExactIn 和 ExactOut 共 108 笔。报告记录可行的最佳单路径、全部有序拆分的穷举最优、实际报价与两项差值。ExactOut 的最大卖出量只约束总输入，中间币数量独立计算。

```sh
XONE_ASYM_OUTPUT="$PWD/asymmetric.json" cargo +1.90.0 test --release --offline --locked \
  -p xone-quote-api --test search_policy three_branch_asymmetric_release -- --ignored --nocapture
```

两项 Release 测试均使用原配置的 1,500 毫秒请求超时和 5 秒报价有效期，限制三跳、三候选、三路拆分、四份网格和 1,500 次分配评估。每个金额重建一次 API，串行请求两个方向的 ExactIn 和 ExactOut。计时从调用进程内 HTTP 服务到收齐响应正文，排除建图、客户端网络和独立穷举。对称储备共 364 笔，按方向和模式分为四组，非对称储备按储备场景分为三组。按最近秩计算各测试整体与分组分位数，要求 P95 ≤ 200 毫秒、P99 ≤ 500 毫秒，且无错误、超时或未达穷举最优的结果。报告中共享分支被裁剪的次数可与金额结果同时核对。未覆盖生产并发、跨节点网络或多链追块负载。

同一视图的并发基准沿用上述 108 份非对称请求。每种储备场景共用一个 API，按批同时发送不同请求，检查批内计时重叠、视图绑定和请求唯一性。报告文件必须为新路径。多链配置的全局并发为 16，单链上限为 15。正常测试可选 1、4、8、15。单链 16 用于过载观察，出现 429 时保留报告并判定失败。

```sh
XONE_LOAD_WIDTH=8 XONE_LOAD_OUTPUT="$PWD/load-8.json" cargo +1.90.0 test --release --offline --locked \
  -p xone-quote-api --test search_policy three_branch_concurrent_release -- --ignored --nocapture
```

验证第 16 个名额能否留给另一条链时，运行以下双链测试。两条本地 EVM 链复用相同的池地址，储备不同。先阻塞计算线程，让第一条链占用 15 个名额，确认同链新增请求触发单链限流。第二条链随后获准一笔，再发一笔触发全局限流。分别核对两种 429 的计数，放行后按各自快照逐跳复算，与整数穷举结果比较。两个方向的 ExactIn 和 ExactOut 均检查 47 个最小单位的同额请求在两条链得到不同结果。该测试人为等待线程，仅用于验收并发准入和报价隔离。

```sh
cargo +1.90.0 test --release --offline --locked -p xone-quote-api --test search_policy \
  -- --exact full_graph_oracle::reserved_slot::two_chain_three_branch_capacity --ignored --test-threads=1 --nocapture
```

普通代币、余额与储备一致的 Uniswap V2 完整结算可在一次同步计算中复用。每个作用域最多保留 8 个源池，每池最多 64 个成功结果，按输入或输出模式、方向和金额区分。只有共享同一底层状态的池才会命中。共享路径改写储备后重新计算，作用域结束即释放。

### 核对最终选中的兑换方案

有地址的 ExactIn、ExactOut 报价在选路及费用比较结束后生成 `executionBinding`，版本为 `xone-execution-binding/1`。它记录调用者、收款人、买卖币种、最终成交量、退款、成交限额、到期时间和报价视图。免地址估算没有此字段。

- `steps` 按最终返回的 `routes` 和每条路线内的跳序展开。`routeIndex`、`hopIndex` 从 0 开始。重复访问同一物理池会保留每一次访问。共享方案的依赖关系见原始路线中的 `inputFromSteps` 和 `poolStateFromSteps`。
- `touchedPoolIds` 和 `allowedProtocols` 按首次出现顺序去重，只列该方案实际使用的池和协议。每一步的 `adapterVersion` 指已提交池的协议适配器版本，`protocolViewId` 标识对应的协议视图。交易编码器、已部署执行合约和签名资格仍需在构建或准备时核实。
- `routesHash`、`costsHash` 分别覆盖报价原始的 `routes`、`costs`。未能计价的费用仍按原有覆盖范围披露。共享方案同时保留基础 `planHash` 和最终 `executionSelectionHash`。

按 `xone_domain::hash` 的规范 JSON 计算 SHA-256 得到 `executionBindingHash`，以 `execution_binding_hash` 参与报价编号计算。缓存命中时变化的快照年龄不参与该摘要。核对时还应与本次请求和当前协议视图逐项比对。摘要本身不能证明链上成交、费用完整性或签名授权。

### 核对成功报价的状态与期限

带地址报价首次返回的 `stateAgeMs` 与发布时保存的快照年龄一致，单位为毫秒。缓存命中和免地址估算在返回前重新计算年龄。缓存命中不会改写首次发布的存证，也不会延长报价有效期。没有独立最终性证明时，`finality` 为 `UNKNOWN`。即使独立执行仿真成功或观测到链头，也不能据此推断最终性。

双向报价在返回前再次核对视图、撤销水位、状态年龄和请求时限。带地址的报价还要核对计划有效期。新计算和缓存命中都通过检查后才计入恢复后的首次成功报价，免地址估算不计入。

相同请求排队后仍须复核缓存的有效性和权限。若请求必须重算，新结果的 `quoteId` 与缓存中的已有 ID 相同，服务保留原存证并返回 HTTP 409 `QUOTE_EVIDENCE_CONFLICT`。此时可重新请求报价。该保护仅在原条目仍驻留于同一副本时生效。通过内部接口 `GET /internal/quotes/{id}/evidence` 核对首次发布的报价和计划。

省略 `statePolicy` 时，只核对本地视图。`observedHead`、`observedAtMs` 和 `stateAgeBlocks` 均为 `null`。要限制落后量，可传入 `"statePolicy": {"consistency":"HEAD","maxAgeBlocks":2}`。此时 Router 向该链的解析服务查询观测头，校验它与报价快照的绑定，并返回观测时间和实际落后量。填 0 要求与观测头一致。Solana 使用 slot 差，包含跳过的 slot。

多来源的 HEAD 观测最多使用本次请求剩余时间的一半，未完成的读取会被取消。只汇总已返回且与当前快照或直接子块匹配的观测，缺少合格观测时拒绝报价。单来源沿用原截止时间。落后来源返回原快照不能覆盖另一来源已确认的直接子块。Router 在读头之后和返回报价之前检查本地进度。观测头和本地已提交高度中较高的一项超过上限时，按剩余预算等待新快照或拒绝请求。比较观测头与本地已提交块时，同高度须完全一致，高度不同时须哈希不同且时间不倒退。仅当高度或槽号相差一时才要求父哈希直接相连。两者相距更远时，中间可能有多个真实区块。

启用 HEAD 策略后，如果解析器已经发布当前快照的直接子块，而本地副本还未应用，Router 最多用剩余时间的一半等待该快照，上限 150 毫秒。子块必须与原快照的链、范围、写入授权和规范分支一致，日志序号加一。EVM 区块高度必须加一。Solana 在线代次必须加一，槽号可跳过空槽。判断 Solana 子快照或连续两次观测头的直接父子关系时，要求槽号严格增大、父哈希精确匹配前块哈希、块哈希变化且时间不倒退。等待期间不持有旧视图。若链已暂停且正在提前重取，只接受这次重取发布的目标视图。追上后重新计算并再次读取观测头，与其他刷新共用一次重试和原截止时间。重算时拒绝观测头回退、同高度哈希冲突或无法验证的跳跃。没有合格观测头时不会退回只看本地年龄的报价。

在单来源 Solana 的 `http-development` 模式下，仍持有合格父快照的后台同步任务可按提示提前读取一次。等待同一父快照更新的请求共享提示。每链每个轮询间隔最多启动一次，常规定时轮询优先。提前读取因定时轮询到达而取消时保留原状态。来源返回未带合格 publication 证明的 503 或同步失败时仍暂停该链。

有地址报价的 `validity.expiresAtMs` 是时间截止点。`validity.maxBlock` 是允许观测到的最高区块或 slot，等于快照高度加上允许落后量，最大取 `u64::MAX`。未指定策略时此字段为 `null`。例如快照高度为 100 且允许落后 2 块时，观测到 102 仍在高度范围内，103 已超限。缓存命中不会顺延时间或高度上限。免地址估算不提供 `validity` 或可执行的报价编号。

### 报价时补齐已知池

在 Kafka 模式下配置 `journal.source_tls`、`journal.source_auth_tokens` 和 `journal.state_control_sources`。后两项以 `source_urls` 中的解析服务地址为键，分别提供对应的访问令牌和私有 gRPC 地址。先升级两端解析器，确保其支持[完整快照校验](../common/protoc/README.md)。在 Router 的 `chains[].pools` 填写已知池的静态配置。未配置控制端点或池清单的链沿用本地视图。

ExactIn、ExactOut 和免地址估算共用按需补池逻辑。Router 通过只读水位查找与本地快照完全匹配的解析器，只向一个匹配端点提交缺池清单。同一条链上锚点与缺池集合都相同的并发请求共享这次补读。解析器仍会核对目录准入和写入权限。报价、补读与等待本地视图更新共用请求截止时间。

解析器成功发布后，Router 还要从日志或检查点取得符合回执水位的本地视图，并核实池已进入路由图。控制接口不传池状态。用 `integration/tools/acceptance/quote_scope_tls_process.py --go <Go解析器> --router <Router> --output <新报告路径>` 可在安装了验收镜像的本机复验从 32 池到 33 池的过程。

补池固定在本次请求的区块或 Bank。补读失败时，只有解析器明确确认原范围仍有效、复查水位未变且本地仍有新鲜可用路径，才可继续用原范围报价。此时 `quality.scopeRecovery.status` 为 `POOL_SCOPE_RETAINED`，`excludedPoolIds` 列出未能加入的池。缺池搜索触及限制时，`quality.scopeRecovery.searchTruncated` 为真，`quality.budgetReasons` 包含 `SCOPE_SEARCH_LIMIT`。

### 链未就绪与快照过期

统一报价和旧版 ExactIn、ExactOut 接口（含免地址估算）在链未就绪时返回 HTTP 503 和 `CHAIN_NOT_READY`。如果快照过期，Router 会在本次报价剩余时间内等待可用的新快照，即使请求省略了 `statePolicy`。等待和重算共用同一截止时间。没有等到足够新的快照时返回 HTTP 503 和 `STATE_TOO_OLD`，不自动降级为过期估算。

单一 HTTP 来源的后台同步从可报价状态收到基线 503 时，若响应带有 `error=CHAIN_NOT_READY`、`publication.kind=BANK` 和完整 `publishedRef`，且该引用与当前合格视图相同或是严格直接后继，Router 会保留该视图。保留还要求没有重组或应用屏障、视图高于撤权水位，且时钟和年龄检查通过。证明只表示正常发布中上一份快照仍有效，不是就绪凭证。证明缺失、格式不合法、引用不匹配、来源返回其他错误或视图已经暂停时，Router 仍会立即暂停该链报价。已暂停视图和冷启动都不会因该字段恢复。

在下次常规轮询之前，Router 最多提前重取一次，计划延迟在起点和起点的两倍之间随机选取。起点取轮询间隔的四分之一与 50 毫秒中的较小值。单来源 Solana `http-development` 同步中，若有报价正在等待本次重试发布首个可用视图，Router 还会按同一随机比例计算提前时间，起点最多为报价预算的 1/16。轮询间隔与报价预算同为 200 毫秒时，常规延迟为 50–100 毫秒，提前时间为 12.5–25 毫秒。提前时间到达且仍有等待者时，须确认原视图仍处于暂停状态、来源有效且未撤权。保留视图时，合格的直接子快照提示也会在计划时间前唤醒这一次重取。请求取消或到期后不再触发提前重取。若剩余时间不足就跳过，异步读取到下次轮询时截止。同步仍需校验权威快照与所需日志，失败期间不使用旧视图。持续离线、手动同步、多来源和 Kafka 不追加这次请求。调试日志 `owner_baseline_retry` 中的 `delay_ms` 记录原计划延迟。初始视图等待和直接子快照提示都可能使 `accelerated` 为真。保留视图后的提前重取成功则安装新快照，再次收到合格证明或到达下次轮询时保留视图，其他错误立即暂停。收到合格 publication 证明时，保留日志使用 `state_source_retained`，暂停日志使用 `state_source_unavailable`。

若严格 HEAD 报价已取得同一 Solana 来源的直接子快照证据，且所用父快照仍是该链刚暂停的版本，可提前唤醒本轮尚在等待的重取。提示只影响这一次读取的启动时间。已过期、已取消或属于其他轮次的提示不生效，重取成功后仍要核对发布对象和目标快照。

单一 Solana 来源的提前重取和暂停后的合格定时读取可携带内部请求头 `x-xone-wait-bank-ms`。等待上限取调用剩余时间与 HTTP 超时中较小值的一半，最多 100 毫秒，不足 1 毫秒则省略。首次基线读取不携带该请求头。等待结束后仍须校验解析器返回的完整快照或观测头。

单一 Solana 来源查询链头时，Router 允许解析器等待下一个 Bank 发布。等待时间取剩余预算与请求超时中的较小值的三分之一，最多 100 毫秒，其余预算留给解析器后续的真实 RPC。暂停恢复等基线重取仍取一半，最多 100 毫秒。Kafka 模式下只有链头查询可携带该请求头。

仅在 `http-development` 的单一 Solana 来源下，原本合格的视图因基线 503 暂停后，常规定时轮询也可在本轮剩余预算内等待正在发布的 Bank。仅沿用同一已暂停视图的身份，不持有可报价快照。撤权、重组、视图过期或其他同步错误会终止这条等待路径。此优化不增加 HTTP 请求，也不用于冷启动或手动同步。

若新报价首次取视图时恰逢上述提前重取或合格的定时读取，且该链返回 `CHAIN_NOT_READY`，请求可等待本次读取的结果。等待时间取剩余报价预算的一半和 150 毫秒中的较小值。多个请求共享本次通知，等待期间不占用快照名额，不额外请求解析器。只有本次同步发布的视图仍是当前视图，且通过有效性、时效和来源权限检查，才可继续计算。失败、取消或等待超时不会恢复旧报价，也不会等待下一轮重试。

这两类错误包含 `chainKey` 和 `stateWatermark`。水位取自返回错误时该链最近一次已发布的本地快照，可能已经撤销。尚无已发布快照时水位为 `null`。未提交的重组记录不会出现在水位中。

| 水位字段 | 含义 |
| --- | --- |
| `numberOrSlot`、`blockHash`、`timestampMs` | 区块高度或 Solana slot、区块哈希、毫秒时间戳 |
| `journalSeq`、`canonicalEpoch`、`onlineGeneration` | 已提交的日志序号、规范链纪元、在线代次 |

整数以十进制字符串返回。水位仅用于排查同步进度，不能据此构建交易或推断链已恢复。请在状态更新后重新报价。

### 判断搜索是否截断及何时重试

ExactIn、ExactOut 和免地址估算都在 `quality.budgetReasons` 列出本次计算实际触发的限制。数组非空时 `quality.budgetExhausted` 为 `true`。例如 `["CANDIDATE_LIMIT", "SIMULATION_LIMIT"]` 表示候选路线被裁剪，且有方案因仿真次数上限未能完成费用比较。路由层拆单容量搜索在尚未找到可行覆盖时发现第 129 条非零路线或用尽 1024 次组合检查，会把 `quality.candidateSearch.searchWorkLimitHit` 置为 `true`，并列出 `SEARCH_WORK_LIMIT`。优化器容量种子搜索会继续网格搜索，最终把同一预算耗尽披露为 `quality.allocationSearch.allocationLimitHit` 和 `ALLOCATION_LIMIT`。仅用完最后一次额度且所有工作已完成时，数组仍为空。数组为空也不代表全局最优。

`quality.allocationSearch.allocationLimitHit` 单独记录分配搜索因自身额度不足而跳过的工作。某一组路径用完局部配额后，剩余方案仍可用请求的剩余额度补算。如果定价中断且分配次数也不足，`budgetReasons` 同时列出 `PRICING_INTERRUPTED` 和 `ALLOCATION_LIMIT`。仅定价中断时不据此推断分配次数不足。

成功响应只提供已经完整计算的金额。判断方案是否经过独立仿真时，请另查验证结果。预算内无法得到完整方案时，HTTP 504 返回 `BUDGET_EXHAUSTED` 或 `TRAVERSAL_BUDGET_EXHAUSTED`。

收到 HTTP 429 后，按响应头 `Retry-After` 指定的秒数暂停请求。分钟配额用尽时，等待时间向上取整至下一分钟窗口，范围为 1 到 60 秒。并发容量暂满时建议等待 1 秒。允许的跨域客户端也可读取该响应头。

### 租户与分钟配额

在 Router 的 `api.tenants` 中按租户名配置策略。使用租户时，`api.auth_token` 必须配置为独立的管理凭据。每个租户的 `auth_token` 通过 HTTP Bearer 传入，不能与其他租户或管理凭据相同。凭据由部署环境提供，不要把实际值写入仓库。

| 租户配置项 | 含义 |
|---|---|
| `allowed_chains` | 当前配置中的链键列表 |
| `allowed_sources` | 允许的快照来源，使用报价中 `quality.source` 的值 |
| `allowed_liquidity_sources` | 允许的流动性来源，缺省为 `["local-amm"]` |
| `allowed_modes` | 允许的金额方向，取值为 `EXACT_IN`、`EXACT_OUT` |
| `allowed_verifications` | 允许的验证级别，取值为 `FAST`、`VERIFIED` |
| `quote_requests_per_minute` | 报价、免地址估算、链和池查询共用的每分钟请求数 |
| `quote_mode_requests_per_minute` | 可选的 FAST 与 VERIFIED 分项上限，两个正整数之和不超过本租户的报价总额 |
| `simulation_requests_per_minute` | `simulate` 与 `build` 共用的每分钟请求数，构建可能触发完整仿真 |

计数按 Router 实例和租户独立维护，每分钟重置。统一报价与旧版接口共用额度，缓存命中也计数。一个租户用完仿真额度后，仍可在自己的报价额度内请求报价。链和池查询只展示符合租户策略的视图。内部管理、交易准备、签名与提交接口不向报价租户开放。

管理端的普通请求、仿真与构建、内部接口分别使用独立计数，私有副本的检查点和证据查询另行计数。各自的每分钟上限均为 `api.requests_per_minute`。管理端的 `/v1/chains` 和 `/v1/quote-options` 延续原有免计数行为。公开健康检查和指标不受租户配额影响。

可在 `api` 或 `api.tenants.<租户名>` 中加入 `"quote_mode_requests_per_minute": {"fast": 90, "verified": 30}`。前者约束本实例所有身份的报价量，两个值之和不超过 `api.requests_per_minute`，后者只约束本租户。两层可分别启用，缺省保留各自原有共享配额。两层均配置时须同时满足两层和原有总额。分项超限返回 429 和 `Retry-After`，不扣其他额度。目录查询和无法解析的请求仍可能用完身份的总额，分项上限不保证最低吞吐量。

`/metrics` 的 `xone_quote_mode_requests_total` 按 `verification` 统计进入三个报价处理器并通过身份验证的请求。免地址估算计入 FAST，无法按请求结构解码或无法识别验证级别时计入 INVALID。按同一个 `verification` 汇总 `xone_quote_mode_results_total`，用 `result="success"` 的增量除以全部结果增量得到完成请求的业务成功率。VERIFIED 仅在同级验证成功时计入成功。限流、取消、过期状态、无路径、验证错误等单列，原有请求、成功和失败计数仅统计通过限流的请求。总耗时直方图 `xone_quote_mode_duration_seconds` 从 HTTP 处理器收到已缓冲的请求体开始，到返回结果或取消为止。

新请求会在访问缓存前校验策略。用报价编号构建或仿真时，原报价和当前视图的来源都须获准。无效凭据返回 HTTP 401，已认证但不允许的操作返回 HTTP 403 和 `TENANT_POLICY_DENIED`。没有指定链的池查询只在可见视图中查找和判断重名。

### 分链查看报价结果

`/metrics` 保留进程汇总，并按已配置的 `chain` 和 `verification` 细分。只有通过身份验证、实际出现过的组合才会生成序列。未配置链统一归入 `__other__`，无法解码的请求归入 `__other__` 和 `INVALID`。链标签不直接使用请求中的任意文本。

- 用 `xone_quote_chain_mode_results_total` 的 `result="success"` 增量除以相同链和模式下全部结果增量，可得已结束请求的成功率。请求开始时先计入 `xone_quote_chain_mode_requests_total`，在途请求可能尚无结果。
- `xone_quote_chain_mode_duration_seconds` 统计处理器耗时。日志 `metered_duration_ns` 使用相同计时样本，外层 `duration_ns.total` 还包含 HTTP 处理开销。分桶使用原始耗时，求和前逐次截断到微秒。
- `xone_quote_chain_stage_duration_seconds`、`xone_quote_chain_worker_traversal_visits_total`、`xone_quote_chain_quality_*`、`xone_quote_chain_comparison_total` 沿用下述聚合口径。后台任务晚于请求结束时，阶段样本也会晚到。
- `xone_quote_chain_final_verifications_total` 按 HTTP 报价所属链、验证模式、引擎和验证结果统计尝试次数。没有 HTTP 报价上下文的直接验证只计入进程总量。

报价的 JSON-RPC 计数按模式发布为 `xone_quote_rpc_*`，按链和模式发布为 `xone_quote_chain_rpc_*`。同一报价内，经主 RPC 读取函数进行的请求复用同一 HTTP 客户端，仍逐次向节点查询。报价工作结束后计数才汇总，取消后仍在收尾的任务可能延后计入。对同一组标签使用同一观测窗口的增量。

- `calls_total` 是启动的逻辑调用数。`success_total` 表示得到非空结果，`missing_total` 表示客户端成功返回 JSON null，`failed_total` 表示调用报错（含客户端拒绝的不合规 null），`cancelled_total` 表示调用结束前被丢弃。四项合计应与调用数一致。调用数大于零时，用非空结果数除以调用数计算非空响应率。这个比例不能表示缓存命中率或证明校验成功率。
- `accounts_total` 统计 Solana `getMultipleAccounts` 请求的地址数和 EVM `eth_getProof` 请求的账户数。`storage_slots_total` 统计后者请求的存储槽数。重复读取重复计入。`found_accounts_total` 统计前者返回的非空账户项和后者返回的证明对象数。证明也可表明账户不存在。
- `elapsed_us_total` 累加每次逻辑调用的微秒耗时。并发调用的时间可重叠。统计范围包括报价使用的节点 JSON-RPC，独立的版本化 Bank 见证 HTTP 读取、进程内状态访问和节点内部重试均不计入。

例如，按链和模式查看最近五分钟的报价 P99 可用以下 PromQL。

```promql
histogram_quantile(0.99, sum by (chain, verification, le) (rate(xone_quote_chain_mode_duration_seconds_bucket[5m])))
```

### 报价阶段耗时

`xone_quote_stage_duration_seconds` 是按 `verification` 和 `stage` 分组的直方图。每次 HTTP 报价只为实际发生的阶段分别记录一次样本，同一请求中的重试和多次候选执行按阶段累计。

| stage | 计时范围 |
| --- | --- |
| queue | 等待报价计算名额、相同请求的在途结果或执行权，以及阻塞任务从提交到开始运行的时间 |
| search | 双向候选搜索，包含裁剪前的费用试算 |
| math | 报价计算线程内的逐跳金额计算与池状态重算，包含反向路径校验与重定价 |
| allocation | 整数分配优化，带地址报价还包括计划生成与共享路径细化 |
| simulation | 候选费用仿真、验证环境准备、最终执行比较和验证，以及验证缓存的证据复核 |

搜索和分配包含其间的路径计算与候选仿真，阶段耗时不能相加。端到端统计使用 `xone_quote_mode_duration_seconds`。快速缓存命中不会再产生搜索或分配样本。合并计算归最初提交工作的请求，后续请求只记录自身等待和额外执行。超时或取消时先结束 HTTP 统计，已启动的计算任务退出后再汇总其阶段耗时。

`xone_quote_worker_traversal_visits_total` 按验证级别累计报价计算线程实际进入的 tick、bin 和位图循环次数。未配置 `max_touched_ticks` 时也统计，包含最终未被选中的路径和失败试算。预算拒绝而未进入的下一次循环不计，相同位置重复访问逐次计数。

### 报价质量指标

`xone_quote_quality_*_total` 按报价方向 `kind` 汇总成功返回的报价和估算。缓存命中会沿用原报价的计算证据。要衡量实际计算工作量，请使用上面的阶段计时和计算线程访问量。

| 需要观察的量 | 同一窗口内的增量口径 |
| --- | --- |
| 预算耗尽率 | `budget_exhausted` 除以 `responses` |
| 平均保留路径数和成交池数 | `retained_paths` 或 `selected_pools` 除以 `responses` |
| 遍历预算用量 | `traversal_steps` 除以 `traversal_samples`。仅统计有预算记录的响应，包含重复访问和失败探测 |
| 候选仿真次数 | `simulation_attempts` 除以 `simulation_samples`，包括普通与共享候选 |
| 优化器执行拒绝率 | `execution_rejections` 除以 `evaluated_candidates`，与最终验证结果分开统计 |
| 输入守恒 | 对照 `input_violations` 和 `input_checks`。处理器返回的守恒或金额差异错误另计入 `conservation_errors` 和 `amount_mismatches` |

分母为零时没有可用比率。`xone_quote_comparison_total` 按方向和 `comparison` 记录互斥的基点区间。与单路径相比，ExactIn 取增加的到账量，ExactOut 取节省的支出量。`gross` 使用毛额，`net` 使用费用可比的净目标，两者均除以相应单路径基准的绝对值。`fee` 是折算到目标币种的费用占所选毛额的比例。基准缺失或分母为零时跳过该项。

`xone_quote_protocol_total` 按链及协议适配器版本计数，每个响应内去重。最多维护 512 组，超出部分累计到 `xone_quote_quality_omitted_protocols_total`。池和代币地址不作为标签。

`xone_quote_final_verifications_total{engine,result}` 按 EVM 和 Solana 分别统计最终验证尝试。每个进入最终验证的方案计一次，同一请求改试其他方案时分别计数。EVM 可以复用本地执行结果再与节点比较，Solana 核对已选方案的独立仿真证据。缓存命中后的证据复核和单纯的候选费用估算不计入。这一计数不能用作仿真进程启动次数。

对同一引擎和时间窗口，用 `rejected` 的增量除以 `success` 和 `rejected` 的合计增量得到有明确结论的拒绝率，分母为零时无样本。`rejected` 包含仿真结算、余额方向或执行证据绑定不一致。`unavailable` 表示缺少独立证据、状态失效、工作进程异常或其他未能形成明确结论的情况。超时 `timeout` 与取消 `cancelled` 单列。

### 报价请求追踪

`/v1/quote`、`/v1/quote-exact-out` 和 `/v1/quotes` 由服务端生成 32 位十六进制 `X-Request-Id`，鉴权或请求体校验失败也返回。公共调用方不能指定内部追踪上下文。每次请求以该 ID 作为根 `trace_id`，另生成 `span_id`。请求 ID 不参与报价哈希或缓存键。

日志级别为 `info` 或 `debug` 时，异步日志队列接收 `quote_trace` 请求摘要。可选 `logging.trace_sample_every` 取 1 到 1000000，默认 1。进程内从第一次成功开始每 N 次成功采一条，失败和取消均保留。采样计数见 `xone_quote_trace_attempted_total` 与 `xone_quote_trace_sampled_out_total`。前者统计尝试入队，事件超过 `max_event_bytes` 或队列已满时仍可能丢弃。可用 `xone_log_dropped_total` 和 `xone_log_write_errors_total` 监测日志损失。

在确定报价视图后，摘要包含请求哈希 `requestHash`、`snapshot_ref`、视图 ID、图和搜索版本。带地址报价使用报价身份哈希，无地址估算使用链与规范化估算参数的合并请求哈希。取链标识、换行符和块哈希的 SHA-256 前 32 个十六进制字符作为 `snapshot_trace_id`，关联解析器的区块追踪。成功时附实际选用的协议与适配器版本，已验证报价另附 `evidenceId`。不记录客户端凭据、地址、原始请求或执行载荷。

`duration_ns.total` 记录 HTTP 处理时长。排队、搜索、路径计算、分配和仿真只记录实际发生的阶段。缓存命中或合并等待不会复制其他请求的计算时长。超时和取消保留原请求的结果，脱离 HTTP 请求的计算线程结束后再发出这一条摘要。失败时 `error_code` 仅允许预定义错误码。请求体过大记录 `PAYLOAD_TOO_LARGE`，其他未识别错误仅记录 `HTTP_<状态码>`，请求取消记录 `REQUEST_CANCELLED`。

`duration_ns.owner_head` 记录 HEAD 策略下 Router 向解析器读取链头的耗时。同一请求内的失败、重试和缓存命中后的重新观测都计入该值。未发起链头读取时省略该字段。此项只写入追踪摘要，不新增 Prometheus 直方图。

只进入一次报价计算线程且耗时为正时，追踪摘要提供 `worker_interval_ns.start` 和 `worker_interval_ns.end`。两者使用同一 Router 进程的单调时钟原点，差值等于 `duration_ns.worker`。缓存命中没有计算区间，多次计算也不把中间等待合并为连续区间。只能在同一进程内直接比较这些时间。区间重叠表示计算任务同时在途，无法据此判断每个线程获得 CPU 的时间。

对完成计量的 HTTP 报价，`duration_ns.pre_meter` 是中间件开始至报价处理入口的耗时，`post_meter` 是计量结束至中间件结束的耗时。两者与 `metered_duration_ns` 相加得到 `duration_ns.total`，不包含响应送达客户端的网络时间。日志还会在有数据时记录 `view_attempts`、保留路径数 `candidate_count`、`budget_ms` 和 `budget_exhausted`。

独立、未命中缓存且无重试的具名 FAST 成功报价可以按以下顺序分析。

- `view`、`admission`、`cache_lookup` 和 `prepare` 覆盖视图与范围准备、请求身份核对、缓存与并发准入、工作任务准备。
- `queue` 累计等待报价计算名额、相同请求交接和阻塞工作线程的时间。等待时间不计入 `view` 或 `cache_lookup`。`worker` 包含搜索和分配，`math` 可嵌在两者中，不重复相加。`resume` 从工作任务记录完成时刻起算，至异步调用方取回结果。
- `response`、`binding`、`cache_lock`、`publish` 和 `final_checks` 对应响应组装、计划绑定及策略核对、写缓存前等锁、缓存发布和最终检查。重试会累计各次耗时。超时后后台任务可能继续运行，不能将这类日志当成单次成功报价进行分段求和。

### 报价计算名额与排队

带地址报价和免地址估算共享 `api.quote_concurrency` 个计算名额。只有需要计算且名额已满的请求才进入队列。可直接复用缓存或加入相同计算的请求不占排队位置。

- `api.quote_queue_capacity` 限制整个实例同时排队的请求组数，范围为 0–1024。同链相同请求共用一个排队位和一个派发次序，按完整请求内容分组，与报价视图无关。多链配置下，容量大于 1 时，每条链要给其他链留出四分之一的位置（向下取整，至少 1 个）。容量为 1 时，各链共享这一个位置。
- `api.quote_queue_wait_ms` 限制单个请求累计等待计算名额的毫秒数，重试共用这笔预算。等待计入报价总时限，最多可配置为 `api.quote_timeout_ms` 的一半，给实际计算至少留出一半时间。

两项缺省均为 0，名额已满时立即返回 HTTP 429。启用时两项都须为正数。dev 和 prod 配置允许 32 组请求排队，每个请求累计最多等待 500 毫秒。队列已满时仍可加入已有组。新组无排队位或单个请求用完排队预算时返回 HTTP 429 和 `Retry-After: 1`，报价总时限先到则返回 `BUDGET_EXHAUSTED`。这两项配置不影响经济策略摘要和报价缓存键。

排队期间释放报价视图。组内首位请求代表全组等待计算名额，取消或超时后按到达顺序接手。代表拿到名额后先取最新视图，直到登记计算、命中缓存、加入已有计算或退出时才解散组。其余请求同时醒来，各自重新获取视图、检查权限和缓存，按需加入已有计算或重新申请名额。排队组不传递计算结果或错误。

可在 `/metrics` 查看当前占用的排队位数 `xone_quote_compute_queue_waiting`。按 `result` 统计的 `xone_quote_compute_queue_total` 每个请求只计最后一次排队的结局。`admitted` 表示拿到名额，`joined` 表示随组解散被唤醒，`timeout` 表示超时，`full` 表示队列已满，`cancelled` 表示取消等待。`xone_quote_compute_capacity_rejected_total` 只统计最终因计算容量限制返回的 429，按最后受限的链级或进程级名额区分。

`api.quote_refresh_concurrency` 限制同时在后台重算的报价数，取值从 0 到 `api.quote_concurrency`，缺省为 0，表示关闭。dev 和 prod 设为 4。该配置不影响经济策略摘要和报价缓存键。

后台刷新共用报价计算名额，不排队。有前台请求排队等待计算名额时，后台不启动刷新。取走名额后，全局仍须空闲至少四分之一的计算名额（向上取整），设有链级名额时该链也须满足同样的比例。名额不足、达到刷新上限或后台通道已满时，本次跳过，下次命中可再试。跳过不计入 429 或容量拒绝。

### 带地址报价的并发与缓存

同链带地址 ExactIn 和 ExactOut 报价使用完整请求哈希协调正在进行的计算。与等待计算名额时的分组不同，这个哈希绑定请求、报价视图、经济与搜索策略以及适用的价格簿。相同请求等待已有前台计算退出后，在自己的截止时间内重新查询缓存。没有可复用结果时重新申请计算名额。

不同请求之间不再按哈希前缀分组排队。已有可复用的 FAST 报价时，即使其他计算占满名额，仍可检查缓存并返回有效报价。复用不会延长有效期。需要独立复核的 VERIFIED 缓存命中仍占用计算名额。

同一请求正在前台计算或复核时，后续请求按进入等待队列的顺序接手，每次唤醒一位。轮到的请求会重新查缓存，取消或过期时由下一位接手。每条链登记的不同请求队列数最多为 `api.quote_concurrency + api.quote_queue_capacity`。交接期间，计算名额可能已归还而队列仍在使用。此时队列表满会拒绝需要新建队列的计算，并计入链级容量拒绝。其他键有效的 FAST 缓存仍可用。

后台只刷新带地址的 FAST `EXACT_IN` 和 `EXACT_OUT` 报价。请求须省略 `statePolicy`，不使用候选计费后端，也不对 Solana 候选计费。若补池失败后沿用原范围，或范围搜索被截断，则跳过刷新。VERIFIED 报价和免地址估算不刷新。后台沿用触发时的报价视图，不发起仿真、RPC 或补池。视图失效或被替换时丢弃结果。

报价在到期前停止复用，预留时间为 `min(api.quote_timeout_ms, routing.quote_ttl_ms / 2)`。有效期减去预留时间就是可复用时长。刷新窗口为 `min(api.quote_timeout_ms / 2, 可复用时长 / 4)`。以有效期 5000 毫秒、超时 1500 毫秒为例，报价可复用 3500 毫秒。在最后 750 毫秒内，若本次是该条目的第二次或后续缓存命中，就尝试刷新。每个条目最多启动一次。

刷新期间，相同请求先查缓存，旧报价仍可复用时立即返回。否则请求等待刷新结束，再查缓存，刷新失败或取消时由前台接手计算。有多个可复用报价时，优先使用到期最晚的一份，到期时间相同则选 `quoteId` 最小的一份。旧 `quoteId` 在原有效期内仍可查询证据、构建交易和仿真。

`/metrics` 中的 `xone_quote_refresh_total` 按 `result` 统计启动（`started`）、发布（`published`）、失败（`failed`）和跳过（`skipped`）。`xone_quote_refresh_retries_total` 单独统计报价视图重试。后台刷新不计入用户请求数、配额、成功率和请求延迟直方图。

### 免地址估算的并发合并

同一 Router 实例中，ExactIn 和 ExactOut 免地址估算按请求内容、已发布的报价视图、配置和已消耗的遍历步数合并正在进行的计算。金额、付款上限、滑点、来源限制或状态策略变化时会独立计算。每次 HTTP 请求仍需通过鉴权和请求配额检查。每个调用者独立核对响应时的视图和新鲜度。

共享计算沿用首个请求的计算截止时间，后加入的请求不会延长它。单个调用者断开不取消其他人仍在等待的计算。最后一个调用者退出时通知计算任务停止，任务退出后释放计算名额。计算结束后不缓存估算结果。可通过 `/metrics` 中的 `xone_quote_estimate_started_total` 和 `xone_quote_estimate_joined_total` 分别查看启动和合并的次数。

### 查询已提交的池状态

`GET /v1/pools/{id}` 使用与报价相同的鉴权和限流。对池 ID 做 URL 编码，建议同时传入 `chainKey`。可用 `viewId` 和 `protocolViewId` 核对当前视图，两者都不能用于读取历史状态。参数不能重复、留空或包含未知字段。

响应包含 `snapshotRef`、两个视图 ID、`graphVersion`、池对象 `pool` 及其 `stateHash`。`available` 表示当前路由图中存在该池的边。协议排除该池时可查看 `unavailableReason`。前端按原始 JSON 展示和复制，避免大整数精度损失。

参数错误返回 400，未知链或池返回 404。跨链同名池返回 409 `POOL_ID_AMBIGUOUS`，请指定链。收到 409 `QUOTE_STATE_CHANGED` 时应刷新报价选项后重试。链未就绪、全链无可报价边或状态过期时返回 503。

### 查询链状态与组合报价能力

`GET /v1/chains` 使用与报价相同的鉴权规则，按链返回本地报价视图的 `ready`、`head`、`snapshotRef`、池数量和各协议视图的能力。它不枚举单个池。`headScope` 为 `LOCAL_QUOTE_VIEW`，没有视图时 `head` 为空。已停用的视图可保留诊断信息，应先检查 `ready`。`configuredConfirmationTag` 是配置的确认策略。当前视图未携带独立最终性证据，`finality` 返回 `UNKNOWN`。

`GET /v1/quote-options` 的能力版本为 `xone-protocol-capabilities/46`。判断双地址 ExactOut 的组合范围时，依次核对以下信息。协议能力中的 `surplusPolicy` 为 `MINIMUM_TARGET_WITH_SURPLUS` 时，Curve Plain2、Plain3、Plain4、MetaUSD direct、StableSwap NG、Crypto2、LFJ、Trident 和 Meteora 限价单池以用户目标作为最低到账量，并披露实际多出。Meteora 限价单池在层边界回退时使用 ExactIn 投入和最低到账限制。Pump 和 Pump AMM 仍按方向性路由规则处理，其余没有该策略声明的协议按 `EXACT_TARGET` 处理。

1. `protocolCatalog` 的 `exactOutCombinations` 按链列出可组合协议、最大跳数、费用、余量、资金来源和状态要求。协议视图只列所属链的规则。`exactOutRouteScope` 保留原有基础路径说明。空组合列表不影响原有单池报价或免地址估算。
2. 每个池的 `exactOutCombinationEligibility` 以 `POOL_ONLY` 标识单池候选资格。`multiHop` 和 `orderedSplit` 分别表示是否满足多跳和有序拆单的单池前提。两项都关闭时查看 `reason`。例如 Pancake V2 缺少完整交换状态时仍可参与免地址估算。
3. 请求时还需核对调用者、收款者、金额、其他池和顺序。以返回报价的 `routes`、`quality.pathPolicy` 和 `protocolViewIds` 为准。候选资格不授权交易准备、签名或广播。

Curve Crypto 两币池的 ExactOut 以同一快照下的 ExactIn 重放为真值。返回输入满足实际输出不少于目标，且 `dx-1` 不满足目标。由于原合约 Newton 容差可能造成非单调，协议只承诺局部最小性，更小的孤立可行输入可能存在。两个夹具的大额和随机测试中，返回输入相对参考输入的偏离上限为 0.1 ppm。

双地址 ExactOut 的 `FAST` 报价也会比较以下同链组合。可在一条路线内衔接不同类型的池，也可将目标买入量分给单协议和混合路线。组合规则中的 `maxHops` 为内核可复算的 8 跳上限。HTTP 搜索配置最多允许 4 跳，发起请求时以 `/v1/quote-options` 的 `limits.maxHops` 为准。

| 链 | V2 池或离散流动性池 | V3 池 |
| --- | --- | --- |
| Base | Aerodrome V2 波动池 | Uniswap V3、带费用上下文的 Aerodrome Slipstream |
| OP Mainnet | Velodrome V2 波动池 | Uniswap V3 |
| BSC | 完整交换状态的 Pancake V2 | 普通 Pancake V3、带奖励账本的 Pancake V3 LM（`pancake-v3-bsc-lm-v4`） |
| Avalanche C-Chain | LFJ Liquidity Book v2.1 | Uniswap V3 |

Avalanche 上的 LFJ 按池中 X、Y 顺序确定方向。报价会计入逐个价格桶消耗时产生的费用。若整数取整使实际输出超过目标，中间代币余量按币种列在 `intermediateSurplus`，末跳多出的买入量列在 `outputSurplus`。涉及 LFJ 的组合在 `quality.pathPolicy` 中标为 `AVALANCHE_LFJ_SINGLE_ROUTE_EXPLICIT_SURPLUS_EXTERNAL_FUNDING` 或 `AVALANCHE_LFJ_ORDERED_ROUTES_EXPLICIT_SURPLUS_EXTERNAL_FUNDING`。

Avalanche C-Chain 的 WAVAX/USDC v2.1 池 `0xd446eb1660f766d533beceef890df7a69d26f7d1` 可使用 [LfjSingleSwap](evm/LfjSingleSwap.sol) 构建双向单池交易。为 `api.lfj_single_execution` 的 `evm:43114` 设置执行器地址 `target` 和运行时代码摘要 `code_sha256`，并将该地址加入模拟目标白名单。默认关闭。对符合条件的指示性报价，向 `POST /v1/quotes/{id}/build` 提交 `{}` 可获取[未签名交易和授权需求](crates/quote-api/src/lfj_execution.rs)。

执行器要求报价中的普通账户本人调用，直接从付款人向池转入绑定金额。ExactIn 检查最低到账。ExactOut 只授权并支付报价反推的输入量，执行时重新调用原池 `getSwapIn`，所需输入发生变化或无法满足目标时回滚。整数取整多出的代币全部交给收款人。池的实际余额与含协议费的储备不符时拒绝执行。模板没有验证部署、账户余额、授权和原生币费用，`ready` 为 `false`。此适配不涵盖 LFJ 与 V3 的组合路线。

在同一构建接口上单独提交 `{"checkLfjFunding":true}`，可按报价区块检查部署代码、付款人类型、代币余额、对执行器的授权和 AVAX 余额。此模式要求 Avalanche 配置唯一 RPC 和创世块哈希。通过 `callerBalance`、`callerApproval` 和 `callerNativeBalance` 查看节点返回的数值。授权需求以绑定输入量为准。

单独提交 `{"checkLfjSimulation":true}` 会先完成资金检查。代币余额或授权不足时，`lfjSimulation.status` 为 `SKIPPED`。仿真成功时，`spent` 和 `received` 必须与原计划一致，包括超额到账。`latest.isSnapshot` 仅表示查询时链头是否仍为报价区块。若缺少可核验的 Gas 估计，`gasEstimate` 和 `nativeBalanceCoversBaseFee` 为空。后者有值时只比较 AVAX 余额与预估基础费，未计优先费。固定区块结果不会启用签名或广播。

单独提交 `{"checkLfjLatest":{"gasLimit":"600000","maxFeePerGas":"50000000000","maxPriorityFeePerGas":"1000000000"}}` 可按单个节点报告的最新区块复查。参数为十进制字符串，费率单位为 wei/Gas，示例值仅展示格式。查看 `lfjSimulation.quoteBlockHash` 与 `lfjSimulation.blockHash` 区分报价块和复查块。复查要求交易计数与 pending 一致、仿真收付与计划相符、Gas 可估算且 AVAX 足以覆盖费用上限。`lfjFees` 包含未签名交易、预估基础费、优先费、合计及按 Gas 上限和最高费率计算的最大资金需求。

单池和双跳都可将上面的费率对象放在 `checkLfjPreflight` 字段中，单独发起最新区块预检。卖币余额和授权都充足时，结果与 `checkLfjLatest` 一致。卖币余额或授权不足时，预检保留交易模板和绑定，返回 `lfjSimulation.status=SKIPPED`、`reason=INSUFFICIENT_FUNDING`。此时检查 `callerBalance` 和 `callerApproval`，响应不含 `lfjFees` 或核签结果。完成充值或授权后重新取价。直接使用 `checkLfjLatest` 或 `checkLfjSigned` 仍会拒绝资金不足的请求。

管理员可单独提交 `checkLfjSigned` 对象，传入上述费率对象 `fees`、构建结果中的 `bindingHash`、交易哈希 `transactionHash` 和外部签名交易 `signedTransaction`。服务在本地恢复签名账户，将 Avalanche 类型 2 交易的签名载荷与重新复查得到的未签名交易逐字节比较。成功时返回 `signedEnvelope` 核验结果。服务不会把原始签名交易发给 RPC 或在响应中回传。单节点复查无法保证节点同步或交易上链时状态不变，仍需独立验证和提交前复查。接口不代签、不广播。

如需在服务重启后继续跟踪交易，可在 `checkLfjSigned` 或 `checkBaseSigned` 对象内加入 `"persistBinding":true`。先配置 `api.transaction_receipt_journal`。写入新记录前，请将读取该文件的实例升级到支持版本 12 的版本。旧版读取器无法识别新记录。核签成功且 `signedEnvelope.bindingPersisted` 为真时，服务已保存链、创世块哈希、报价 ID、交易哈希和兑换绑定。版本 12 还保存核签时的预计收付、nonce、Gas 参数和校验摘要。日志不保存 EVM 签名原文。此步骤不会广播交易，也不会生成节点观测记录。

外部钱包提交后，首次查询对应链的回执接口即可发送 `{"transactionHash":"0x…","bindingHash":"…","persist":true,"checkPending":true}`，无需重传完整绑定。服务从日志恢复绑定，再查询节点。响应中的 `bindingSource` 为 `SIGNED_BUILD` 时，`quoteId` 指向本地核签时使用的报价。该标记只说明绑定来源，交易收录、结算和最终性仍须另行核对。

版本 12 对应的单笔回执还会返回 `registrationReview`。其中 `spent`、`received` 为登记时的预计支出和到账，`maxInput`、`minOutput` 为执行限额。金额均以代币最小单位表示。实际成交请查看 `settlement`。原有版本 11 记录仍可查询，不返回此字段。分页列表仅返回跟踪所需的数据。

若未保留这两个哈希，管理员可调用 `POST /v1/transactions/evm/tracked` 找回通过 `persistBinding` 登记的交易。发送 `{"chainKey":"evm:8453","limit":4}` 查询 Base，或使用 `evm:43114` 查询 Avalanche。默认每页 4 笔，最多 16 笔。结果按交易哈希升序排列，将 `nextAfter` 作为下一次请求的 `after`，直至 `nextAfter` 为空。遍历期间新增的交易可能排在游标之前，下次全量核对时请从首页开始。

默认只读日志。`items` 中的 `status`、`revision` 和 `reorganizations` 表示本次查询前的记录。`REGISTERED` 表示已登记且尚无节点观测。每项提供 `transactionHash`、`bindingHash` 和 `quoteId`，可用前两个字段查询对应链的完整回执。

加入 `"refresh":true` 可逐笔复查并保存观测。服务会核对待打包状态，并保留该笔交易此前启用的检查。查看每项的 `refresh.status` 或 `refresh.error` 判断本次结果。失败项可通过对应链的回执接口单独重试。每笔复查消耗一次仿真请求额度。遇到配额或总时限不足时，`stopped` 给出原因，使用 `nextAfter` 继续处理剩余交易。查询和复查均不提交交易。

复查时可用 `checks` 为当前页的每笔交易增加核账要求。翻页时请重复传入相同的 `checks`。成功写入日志后，省略检查项或传入 `false` 都不会关闭该笔交易已保存的检查。失败项不会保存本次新增的要求，重试时请再次指定。两条链均支持 `checkBalances`、`checkWitness`、`checkStateProof`、`checkTokenProof` 和 `checkFinality`。以下两个请求分别展示各链的核账选项。

```json
{"chainKey":"evm:8453","refresh":true,"checks":{"checkPoolBalances":true,"checkWitness":true}}
```

Base 的 `checkPoolBalances` 自动开启余额核对。成交或回滚时检查两池、执行器和授权额度。`checkTokenProof` 会同时开启逐池核账和账户证明。指定 `checkStateProof` 或 `checkTokenProof` 时，交易必须是块内末笔。若要核对从回执到两端终局标签的连续区块头，可同时指定 `checkFinality`。仅在两端标签均已覆盖交易且处于下述验证范围内时使用。

```json
{"chainKey":"evm:43114","refresh":true,"checks":{"checkFinality":true,"checkTokenProof":true,"checkAllowance":true}}
```

Avalanche 的 `checkFinality` 自动开启双节点复核，`checkTokenProof` 自动开启 `checkStateProof`，后者开启余额核对。证明和终局检查沿用单笔回执的适用范围，尚无回执时会失败。仅查询日志时请省略 `checks`。传入 `null`、未知字段或其他链的专属字段会返回 `INVALID_RECEIPT_REQUEST`。

Avalanche 的 BTC.b 与 USDT 可经 USDC 构建双向两跳 ExactIn 和 ExactOut 交易。仅支持 LFJ 池 `0x2d8c887a9b691f2b185d76cb3f7408163bc6717d` 和 Uniswap V3 池 `0x804226ca4edb38e7ef56d16d16e92dc3223347a0`。在 `api.lfj_v3_execution` 的 `evm:43114` 条目配置 [LfjV3Swap](evm/LfjV3Swap.sol) 的 `target` 与 `code_sha256`，并将地址加入模拟目标白名单。该地址需与单池执行器分开。默认关闭。

向 `POST /v1/quotes/{id}/build` 提交 `{}` 获取 `xone-lfj-v3/1` 未签名模板。[构建器](crates/execution-plan/src/lfj_v3.rs) 重新计算两跳收付，仅要求授权实际输入。ExactOut 的 `binding.mid_delivered` 为第一跳交付量，`binding.mid_input` 为第二跳用量，差额转回 `intermediateSurplusRecipient` 指定的付款人。末跳超额随全部输出转给收款人。

ExactIn 调用 `executeExactIn`，把第一跳实际收到的 USDC 全部投入第二跳。构建时的中间量用于核对报价，执行时按余额增量支付，执行器原有的 USDC 余额须保持不变。任一跳未花完指定输入或最终实收低于 `binding.min_output` 时，整笔回滚。

组合路线也可单独使用上述 `checkLfjFunding`、`checkLfjSimulation`、`checkLfjPreflight`、`checkLfjLatest` 或管理员专用的 `checkLfjSigned`。按报价中的池顺序选用执行器。节点检查包括两座池、工厂、LFJ 实现及三种代币的代码，还会读取 USDC 和 USDT 代理槽并核对实现。成功的仿真须返回与报价一致的卖出量、到账量和退回付款人的 USDC 最小单位数。最后一项见 `lfjSimulation.intermediateSurplus`，跳过仿真时为空。核签会比对相应方法的完整调用数据和最新 nonce。检查结果仅反映单个节点的状态，`ready` 仍为 `false`，不会自动提交交易。

本地回放可用 `xone_simulation::lfj_settlement::reconcile_mixed` 核对单笔签名交易。调用方提供可信的报价绑定、费用上限和本地虚拟机观测。成功时，两池事件和余额变动须与固定快照报价逐项一致，包括 ExactIn 的中间量和最终实收。合约允许在最低到账量以上成交，固定快照核账的判据更严格。回滚时核对费用和 nonce，并确认代币及授权没有变化。该结果无法证明主网收录或终局。

整块回放使用 `reconcile_block`，同一块内的订单须使用相同的执行器及池快照。双跳路线的首笔成功交易仍须匹配快照。之后的 ExactIn 以两池事件中的实际成交量核对中间币流向与最终到账，仍须满足签名中的最低到账量。ExactOut 按签名中的指定金额和退款核对。每行的 `before`、`after` 记录区块首尾余额，按账户与代币合并后验证。

`LfjReplayJournal::record` 按高度独立保存核账摘要。需要跟踪连续区块时，用单独的日志文件调用 `record_branch`，按链的修订号提交连续区块。用 `branch_tip` 读取当前链顶，`load_branch` 查询当前分支的指定高度。替换旧块会同时撤销其后代。后继块沿用保留分支上的成交状态，首笔 ExactIn 可能已受上一块影响。该模式仅核对提供的本地交易块和共享账户，无法证明主网终局。

一次 `record_branch` 只追加一条日志，整批序列化后含校验信息和换行最多 64 KiB。文件上限为 16 MiB。超过任一限制返回 `RECEIPT_JOURNAL_LIMIT`，本批不生效。需要原子替换的多个高度须一次提交。

旧版执行器仅支持 ExactOut。启用 ExactIn 前需部署含 `executeExactIn` 的新版合约，并同时更新 `target`、`code_sha256` 和目标白名单。模板构建阶段不会读取节点上的运行时代码。

#### Avalanche 卖币授权回执

管理员可用 `POST /v1/transactions/lfj/approval-receipt` 核对外部钱包提交的 ERC-20 授权。请求只包含授权条款、交易哈希和可选检查开关。服务不接收私钥，不代签或广播。过期报价的授权仍可核账。

| 字段 | 要求 |
|---|---|
| `transactionHash` | 外部钱包返回的类型 2 授权交易哈希 |
| `executionAdapterVersion` | `xone-lfj-single/1` 或 `xone-lfj-v3/1` |
| `owner`、`token`、`spender` | 付款人、卖币和已配置的对应执行器。单池支持 WAVAX、USDC，双跳支持 BTC.b、USDT |
| `amount` | 授权调用的十进制整数字符串，归零传 `"0"` |
| `checkPending` | 没有回执时核对待打包授权原文，已收录时补充签名中的 Gas 和费率上限 |
| `checkWitness` | 使用 Router 配置的第二节点复核 |
| `checkFinality` | 同时复核两个节点的 finalized 标签及祖先关系 |
| `checkTokenProof` | 核对代币合约和分区存储中的授权额度，代理代币同时核对实现 |

服务将签名人、代币合约、授权对象和金额与实际调用逐项比对，并核对交易根、回执根和授权事件。`NOT_OBSERVED` 表示尚未查到回执，不能据此判断交易已丢弃。`SUCCESS` 和 `REVERTED` 都会返回 `settlement`，其中 `fee` 是实际 Gas 费用，`allowanceAfter` 是执行块末额度。同一块内的其他调用可能改变额度。Helicon 延后结算时，代币证明要求交易区块处于结算窗口末尾。节点提供的 finalized 标签不能独立证明共识最终性。

指定 `"checkPending":true` 后，节点若报告交易仍在等待打包，服务会读取原始签名交易并核对链、签名人、哈希、目标代币、授权调用和费用字段，再检查回执是否在查询期间出现。通过后返回 `PENDING`。`pending` 内的 `nonce`、`gasLimit`、`maxFeePerGas` 和 `maxPriorityFeePerGas` 均为十进制字符串。费用上限不表示已扣款。未查到交易时仍返回 `NOT_OBSERVED`。如果同时要求存储证明或 finalized 标签覆盖，未收录时查询会失败。

已收录时，`checkPending` 会让 `settlement` 同时返回签名费用上限。要复查调费交易，分别提供原交易和新交易的哈希，每次都要核对同一付款人、同一授权条款和签名中的 nonce。没有原交易的验签记录时，单凭授权文件不能判断两笔交易是替换关系。Router 不在授权回执中返回或保存签名原文。

#### Avalanche 兑换回执

管理员可调用 `POST /v1/transactions/lfj/receipt` 查询外部钱包已提交的 Avalanche LFJ 单池或 LFJ/V3 双跳交易。请求中传入交易哈希 `transactionHash` 和构建响应中的完整 `binding`。服务从节点读取原始交易，核对签名、执行器、调用参数、交易根和回执根。可在 `api.lfj_receipt_witness_rpc` 配置另一节点并在请求中指定 `"checkWitness":true`。不同节点地址本身无法证明运营商或故障域独立。

`receiptCommitment` 给出回执承诺的来源。早期 Coreth 区块使用自身的回执根。Helicon 激活后，`coreth-sae` 使用首个覆盖目标高度的后继结算头，核对 `windowStart` 至 `windowEnd` 的完整回执序列与日志 Bloom，并在返回前重查目标块和结算头。每个节点最多向后查询 32 个高度，结算窗口最多 16 块、4,096 笔交易，证据预算 16 MiB。证据不足或超限时返回错误。执行器代码来自按交易区块哈希读取的节点结果，不构成账户状态证明。

默认情况下，`NOT_OBSERVED` 表示未查到回执。成交时 `SUCCESS` 的收付依据 ERC-20 转账与两侧对应的池事件，双跳中间退款见 `settlement.intermediateSurplus`。`REVERTED` 的收付为零，仍按签名中的费率上限、区块基础费和实际 Gas 核算费用。事件核账不提供独立账户余额证明。接口不提交交易，也不将调用方提供的绑定认定为已验证报价。

若要区分节点未见交易与等待打包，可指定 `"checkPending":true`。没有回执时，服务用 `eth_getTransactionByHash` 查询交易。节点未见交易时仍返回 `NOT_OBSERVED`。节点报告交易待打包时，服务通过 `eth_getRawTransactionByHash` 读取签名原文，核对交易哈希、链、签名人、执行器和兑换参数，再复查回执。核对通过时返回 `PENDING`，`pending` 中列出 nonce、Gas 上限及两项费率上限，`settlement` 为空。此状态只反映查询时节点的观察，无法保证交易被打包或成交。启用账户证明、代币证明或终局检查时仍须提供回执。

请求中指定 `"checkBalances":true` 时，节点须支持带交易索引的 `debug_traceCall`。服务按执行区块哈希读取交易前状态。非末笔使用下一笔交易前的状态作为执行后状态，末笔使用同一区块的最终余额。Helicon 下仍按执行块查询。核对付款人 nonce、AVAX 扣费、代币支出、收款人实收及池余额。双跳还核对 USDC 退款和执行器余额。结果见 `settlement.balances`，其中 `tokens` 按代币和账户地址索引。余额来自节点观测，未验证状态树证明。

Avalanche 单笔查询或批量复查可指定 `"checkAllowance":true`，同时开启余额核对。服务按相同的交易前后位置读取付款人对执行器的卖币授权。结果见 `settlement.balances.allowance`，其中 `DECREMENTED` 表示按实际支出扣减，`UNLIMITED_UNCHANGED` 表示授权维持 uint256 最大值，`REVERTED_UNCHANGED` 表示回滚后额度未变。其他变动会导致核账失败。

同时开启 `checkTokenProof` 时，服务还会从代币账户的存储根验证执行后的剩余额度，结果见 `tokenProof.allowance`。该组合沿用下述块尾和结算窗口限制。交易前的额度仍来自节点读数。持久化后，单笔恢复与批量复查继续执行已开启的授权检查。

如需执行后账户证明，指定 `"checkStateProof":true`。此选项自动开启余额核对，仅适用于交易是执行块末笔、且该块是结算窗口最后一块的情况。节点须支持按规范区块哈希读取 `eth_getProof`。服务按 Coreth 五字段账户编码核对付款人的 AVAX 余额、nonce 及执行器代码哈希。Helicon 下使用后继结算头的状态根。结果见 `stateProof`。

如需同时验证代币余额，指定 `"checkTokenProof":true`。此选项自动开启 `checkStateProof` 和 `checkBalances`，沿用上述末笔与窗口限制。节点还须提供 Coreth 分区后的物理存储槽证明。服务从同一状态根核对代币账户、代理指向及实现代码哈希，逐项验证 `settlement.balances.tokens` 中的执行后余额。结果见 `tokenProof.tokens`。仅支持已固化的 WAVAX、BTC.b、USDC 和 USDT 合约版本。未知版本或证明不完整时请求失败。交易前余额仍来自节点观测。

指定 `"checkFinality":true` 会自动开启双节点复核。两端须分别提供从回执结算头到各自 `finalized` 头的连续父哈希链，在共同高度确认哈希一致，并在返回前复查。每端最多验证结算头后的 64 个高度，额外证据预算 16 MiB。超限返回 `EVM_NODE_RECEIPT_BODY_LIMIT`。成功时 `finality.finalizedTagCoversAnchor` 为真。该字段表示双节点标签覆盖，顶层 `finalized` 仍为假，没有独立验证共识。要求状态证明或终局核验时，查不到回执会返回错误。

配置 `api.transaction_receipt_journal` 后，可在首次查询时提交完整 `binding` 和 `"persist":true`。重启后用 `{"transactionHash":"0x…","bindingHash":"…","persist":true}` 恢复原绑定并重新查询节点。已开启的待打包、余额、见证、账户证明、代币存储证明与终局标签核对会继续执行，包括上述距离限制。启用代币存储证明后使用版本 8，按结算头保存代币证明结果的摘要。启用待打包核对后使用版本 9，保存该选项及待打包观测摘要，仍可读取版本 6 至 8。开启授权核对后使用版本 17，按执行区块保存授权变化的独立摘要。重复的相同观测不追加记录。日志与 Base 和 Solana 共用文件锁及 16 MiB 容量，启用前应确保所有读取此文件的版本均支持该格式。LFJ 记录不保存签名交易原文。

Base 的 `aerodrome-slipstream-context` 池可与表中的 Base 池组合。动态费用按调用者的原始地址计算，缺少相应费用记录时该池不能参与报价。共享池按执行顺序更新价格、奖励和预言机观测。组合报价在 `quality.pathPolicy` 中标为 `BASE_SLIPSTREAM_SINGLE_ROUTE_ORIGIN_BOUND_EXTERNAL_CALLBACK_FUNDING` 或 `BASE_SLIPSTREAM_ORDERED_ROUTES_ORIGIN_BOUND_EXTERNAL_CALLBACK_FUNDING`。

在 Rust 中，`SlipstreamState.observations` 使用 `Arc<[SlipstreamObservation]>`。从原有向量构造时使用 `observations.into()`，修改独立分支时通过 `Arc::make_mut(&mut state.observations)` 取得可写切片。读取和克隆候选池时共享观测记录，写入时保留父快照和其他候选的内容。JSON 数组、Protobuf 字段及顺序保持不变。副本内存预算仍按完整序列化大小计量。

其中 Base WETH/USDC 的指定 Slipstream 和 Uniswap V3 两条直达路线可用 [base_v3_split](crates/execution-plan/src/base_v3_split.rs) 生成 [BaseV3Split](evm/BaseV3Split.sol) 的未签名交易和授权额度。仅限普通账户本人调用，使用计划指定的收款人和顺序。合约按秒检查期限，编码最后一个严格早于报价到期毫秒的整秒。

指定 Slipstream 池也支持独立单跳 ExactIn 和 ExactOut。为 `evm:8453` 单独配置 `api.base_slipstream_execution` 下的 `target` 和运行时代码 `code_sha256`，将 [BaseSlipstream](evm/BaseSlipstream.sol) 地址加入模拟目标白名单。单池和拆单必须使用不同地址。该配置默认关闭。[本地单池回放](../integration/README.md#base-slipstream-单池执行回放) 仅使用隔离环境的地址与运行码。

在 `api.base_v3_split_execution` 下为 `evm:8453` 配置执行器地址 `target` 和运行时代码的 `code_sha256`（64 位小写十六进制），并将地址加入该链的模拟目标白名单。此功能默认关闭。对符合条件的指示性报价，向 `POST /v1/quotes/{id}/build` 提交 `{}` 可获取模板，余额和授权均为未知。已配置 OP 费用来源的模拟路径继续使用原有流程。

以下构建、核签和回执查询适用于这两类交易。单池响应使用 `xone-base-slipstream/1`，拆单使用 `xone-base-v3-split/1`。单池 ExactIn 没有中间结算，`routeSettlementHash` 为空。ExactOut 的授权按允许的最高输入计算，剩余授权与未用预算分别核对。

单独提交 `{"checkBaseFunding":true}` 时，Base 必须配置唯一 RPC。服务按报价区块核对执行器代码、调用者账户类型、输入代币余额和授权。检查结果仅代表该节点在固定块的观察。即使余额和授权都充足，仍需独立执行验证、OP 费用估算和最新状态复核，`ready` 仍为 `false`。[本地整单回放](../integration/README.md#base-双池整单执行回放) 使用受控代币，不证明主网部署。

单独提交 `{"checkBaseSimulation":true}` 会先完成上述资金检查。余额和授权覆盖最大输入时，服务用原调用者和交易数据在报价区块调用执行器，逐项核对返回的输入和输出。资金不足时 `baseSimulation.status` 为 `SKIPPED`。执行成功时可从 `spent` 和 `received` 读取原子量。该节点返回的执行器收付值仍需独立核账。

`baseSimulation.latest.isSnapshot` 只说明查询链头时它是否仍是报价区块。链头推进后，结果仍对应原报价区块。`baseSimulation.gasEstimate` 为空表示缺少可校验的固定块估计。有值时 `estimatedBaseFee` 按估算的 Gas 量乘以该块的基础费计算，不含优先费、L1 数据费和运营费。仿真成功也不会开放签名或广播。

建议先提交 `{"checkBaseFunding":true}` 检查卖币余额和授权。资金充足时，向同一报价的构建接口单独提交 `checkBaseFees` 对象估算四项费用，并比对两次响应的 `executionAdapterVersion` 和 `bindingHash`。若余额或额度不足，费用检查返回 HTTP 422 和 `BASE_V3_SPLIT_FUNDING_REQUIRED`。补充资金或授权后须重新取价。参数使用十进制字符串，两个费率的单位均为 wei/Gas。下列数值仅供本地测试。

```json
{"checkBaseFees":{"gasLimit":"600000","maxFeePerGas":"7","maxPriorityFeePerGas":"5"}}
```

服务在报价区块检查资金和授权，按指定 Gas 上限和费率仿真，读取普通账户的区块 nonce 和原生币余额。成功时 `opFees.status` 为 `ESTIMATED`，`opFees.estimate.unsignedTransaction` 为本次估算使用的 EIP-1559 未签名交易。交易更换 nonce、Gas 上限、费率或调用数据后须重新估算。

`totalFee` 为基础费、有效优先费、L1 数据费和运营费之和，单位为 wei。优先费率取请求上限和最高费率扣除基础费率后剩余空间的较小值。L1 数据费和运营费分别由同块 GasPriceOracle 对未签名交易和估算 Gas 量计算。`nativeBalanceCoversEstimate` 仅比较该块余额与估算值，未考虑待处理交易和签名后的实际费用。结果不保证余额足以广播，仍需独立验证费用和交易执行。

管理员可在报价有效期内向同一接口单独提交 `checkBaseSigned` 对象，核对外部钱包已经签名的 Base 单池或双池交易。请求中不要包含私钥。四个必填字段如下。

| 字段 | 来源 |
|---|---|
| `fees` | 上次 `checkBaseFees` 的三个费率和 Gas 参数 |
| `bindingHash` | 原构建响应中的交易绑定摘要 |
| `transactionHash` | 完整签名交易的 Keccak-256 哈希，带 `0x` 的小写十六进制 |
| `signedTransaction` | 外部钱包签名的 type 2 交易，带 `0x` 的小写十六进制 |

服务恢复签名人，验证链、目标、金额、调用数据、空访问列表和费率，再以报价区块的 nonce 重建未签名交易并逐字节核对。签名原文仅供本地校验，不提交给 RPC 或写入响应。顶层 `signed` 和 `requiresSignature` 描述返回的未签名模板，`signedEnvelope.signatureVerified` 和 `templateMatched` 描述用户提交的签名。

`opFees` 保留未签名估算。`signedEnvelope.fees` 在固定块首笔 L1 属性交易符合 Jovian 格式时，使用完整签名字节重算 L1 数据费，并按估算 Gas 量核对运营费。可比较 `cost.gross_charge`、`cost.maximum_funding` 和 `nativeBalanceCoversMaximum`，分别查看预计总费用、按上限计算的资金需求及余额是否覆盖该值。结果仍依赖节点数据与指定费用模型，不证明分叉适用性、区块最终性或已发生的扣款。

外部钱包提交交易后，管理员可向 `POST /v1/transactions/base-split/receipt` 发送交易哈希 `transactionHash` 和构建响应中保存的完整 `binding` 对象。查询无需原报价缓存。请从可信记录取回原始绑定，调用者提供的摘要只能检查内容一致性，无法证明报价来源。

若在 `checkBaseSigned` 内启用了 `persistBinding` 并确认保存成功，可直接按上文的交易哈希和绑定摘要查询，无需等待首次回执写入后再重启。

默认情况下，节点尚未返回回执时，`status` 为 `NOT_OBSERVED`，交易仍可能在等待打包。查到回执后，服务核对区块头、交易根、回执根、签名和执行器调用，按实际 Gas 用量与区块首笔 L1 属性交易复算费用。`SUCCESS` 返回逐腿转账、总收付和未用输入额度，未用额度留在付款人账户。`REVERTED` 仍计交易费用。核验不一致或查询时发生区块替换会报错。接口不会提交交易。默认结果来自单个节点，不能确认最终性。

成功回执必须按签名指定的池顺序提供事件，单池一组、拆单两组。每组先由池向收款人转出买入代币，再由付款人向池支付卖出代币，随后该池发出 `Swap`。服务核对执行器、收款人、两种代币的有符号数量与两笔 `Transfer` 是否一致，并校验事件中的平方根价格、流动性编码和活跃 tick。即使总收付一致，缺少池事件或逐腿金额不符也会拒绝。成交和回滚的 Gas 用量均须达到签名调用数据对应的基础下限。

如需跟踪等待打包的交易，指定 `"checkPending":true`。未查到回执时，服务用 `eth_getTransactionByHash` 区分节点未见交易与待打包交易。对后者再读取 `eth_getRawTransactionByHash`，核对 Base 链 ID 8453、交易哈希、签名人、对应的执行器和调用参数，并复查回执。确认仍无回执时返回 `PENDING`，`pending` 中列出十进制字符串 `nonce`、`gasLimit`、`maxFeePerGas` 和 `maxPriorityFeePerGas`。这些费率上限不代表实际费用。节点未见交易时仍返回 `NOT_OBSERVED`。两种状态下 `settlement` 均为空，无法据此判断最终成交结果。

在查询中加入 `"checkBalances":true`，服务会用 `debug_traceCall` 按交易索引读取交易前和下一笔交易前的状态。若目标是块内最后一笔，则按区块哈希查询块尾状态。`settlement.balances` 给出付款人原生币余额、输入代币余额、收款人输出代币余额及付款人 nonce 的前后值。回滚时两种代币余额应不变，原生币仍扣费。此检查要求节点保留相应状态并支持按交易索引追踪。

如需逐池核账，指定 `"checkPoolBalances":true`。服务自动开启 `checkBalances`，在相同的交易前后状态读取所有参与兑换的池和执行器的两种代币余额，以及付款人授予执行器的卖出代币额度。结果见 `settlement.balances.poolAudit`。其中 `pools` 按池地址索引，卖出代币增加量和买入代币减少量必须分别等于该腿实际支出与到账量。`executor` 的两种余额均须保持不变。回滚时各池余额和授权也必须不变。

`allowance.before` 和 `allowance.after` 记录授权额度。`behavior` 为 `DECREMENTED` 表示按实际支出扣减，为 `UNLIMITED_UNCHANGED` 表示成交前后均为 uint256 最大值，为 `REVERTED_UNCHANGED` 表示回滚后额度未变。默认使用节点读数，可通过下述代币证明核对执行后的剩余额度。

配置 `api.transaction_receipt_journal` 后，首次查询可同时传入 `"persist":true` 保存原始绑定与核账结果。服务重启后，向相同接口发送 `{"transactionHash":"0x…","bindingHash":"…","persist":true}` 即可恢复绑定并重新查询节点。请保存首次响应中的两个哈希。恢复和批量复查会沿用已开启的余额核对、逐池核账和待打包查询。Base 日志默认使用版本 2，开启待打包查询后使用版本 10。开启逐池核账后分别使用版本 12 和 13。旧记录可在复查时升级。日志保留首次待打包观测中四个签名字段的摘要，防止同一交易哈希在重启后出现矛盾的观测。原始签名交易不会写入 Base 记录。日志与 Solana 共用 16 MiB 容量和文件锁，启用 Base 记录前请确认所有读取此文件的服务版本支持该格式。

`settlement.balances.nativeAccounts` 按地址列出付款人、区块受益人、基础费金库、L1 数据费金库及运营费金库的原生币余额。若付款人也收到费用，`payerCost` 会列出返还给付款人的费用及净扣款。`journal.revision` 跟踪记录变化，重复的相同观测不会追加记录。`journal.reorganizations` 统计已观测回执消失或直接换块的次数。节点暂时没有索引到交易也可能导致计数增加，不能据此确认链重组。旧服务无法读取含 Base 记录的混合日志。

对块内最后一笔交易，可指定 `"checkStateProof":true` 自动开启余额核对，并按规范区块哈希读取 `eth_getProof`。服务用回执所在区块头的 `stateRoot` 验证每个原生币账户的执行后余额、付款人的 nonce 和执行器的代码哈希。若启用双节点复核，两端都要提供有效证明。无回执、交易后面还有其他交易或证明不符时，检查失败。

`stateProof.nativeAccounts` 按地址返回十进制余额字符串，`stateProof.executorCodeHash` 为执行器字节码的 Keccak-256。核验范围限于上述块尾账户数据。此选项可与 `checkPoolBalances`、`checkFinality` 组合，持久化后恢复与批量复查会继续要求账户证明。

指定 `"checkTokenProof":true` 时，服务同时开启 `checkStateProof` 和 `checkPoolBalances`，在同一块尾状态根下验证 WETH 和 USDC 的账户与存储。核对范围包括付款人的卖币余额、收款人的买币余额、所有参与兑换的池和执行器各自的两种代币余额，以及付款人授予执行器的卖币额度。结果见 `tokenProof.tokens` 和 `tokenProof.allowance`。交易前的余额与授权仍取自节点观测。

代币证明只支持已固定代码哈希的 Base WETH 和 USDC 版本。服务还核对 USDC 代理实现槽、实现地址 `0x2ce6311ddae708829bc0784c967b7d77d19fd779` 和实现代码哈希。未知版本或证明不符时检查失败。启用账户证明的日志使用版本 15，启用代币证明后使用版本 16。恢复和批量复查沿用已保存的证明要求。

如需第二个节点复核，保留 Base 的单个主 RPC，在 `api.base_receipt_witness_rpc` 配置另一端点，并在回执请求中加入 `"checkWitness":true`。两端均须支持完整回执查询、按交易索引追踪和 `finalized` 标签。远端使用 HTTPS，配置检查会拒绝相同主机和已知共用运营商的地址。本地测试可使用两个端口不同的回环 HTTP 服务。不同地址本身无法证明运营商或故障域独立。

双节点查询会自动核对余额。服务取两端报告的较低 `finalized` 高度，比对该高度的区块哈希，并分别完成目标交易核账。两端结果一致时，`witnessCheckpoint` 给出公共检查点，`witness.finalizedTagCoversReceipt` 表示两个标签是否均已覆盖目标交易。未观测交易时该标记为 `false`。顶层 `finalized` 和 `verified` 仍为 `false`。任一节点不可用或结果冲突时，双节点请求失败，不会退回单节点结果。

只开启 `checkWitness` 时，服务检查两个标签与目标区块之间的同高哈希及相邻父哈希。非相邻区块之间不逐块追溯，标签覆盖不能证明完整祖先链或 L1 最终性。启用持久化后，恢复同一记录会继续使用双节点。检查点推进且覆盖结论未变时，无需追加日志。已记录覆盖后，如交易消失、换块或标签退回到交易高度以下，服务返回冲突并保留旧记录。

指定 `"checkFinality":true` 会自动开启双节点和余额核对。服务逐块验证回执到两端 `finalized` 标签的 Jovian 区块头与父哈希，核对重叠区间并复查规范链。两端都须覆盖该交易。结果中 `finality.blockNumber` 和 `finality.blockHash` 标识较低的公共头，`finality.finalizedTagCoversReceipt` 为真。该检查基于两端报告的区块头，未独立验证以太坊 L1 最终性，顶层 `finalized` 和 `verified` 仍为假。

每端标签最多领先回执 64 个区块，额外证据预算为每端 16 MiB。超限返回 `EVM_NODE_RECEIPT_BODY_LIMIT`。无回执、标签落后或父链冲突时核验失败。持久化后，版本 14 及以上的 Base 记录保留公共头，复查时继续执行严格检查并核对旧锚点。公共头推进会更新日志。若后续标签超出窗口，复查也会失败并保留上次成功记录。

BSC 上的 LM 池也可与普通 Pancake V3 组成同工厂多跳或拆单。组合报价校验池的部署、快照时间和 MasterChef 公共参数，按池维护奖励与迁移状态。仅使用 V3 的 LM 组合在 `quality.pathPolicy` 中标为 `SIMPLE_PATH_SINGLE_FACTORY_EXTERNAL_CALLBACK_FUNDING` 或 `ORDERED_SINGLE_FACTORY_EXTERNAL_CALLBACK_FUNDING`。独立 LM 单池报价沿用原有策略。

各工厂分别按链和协议校验。同工厂路线的 `factory` 为对应工厂地址，跨工厂路线的 `factory` 为空。多条路线共享池时，必须按返回顺序使用更新后的池状态。未涉及 Slipstream 的 V2/V3 混合组合在 `quality.pathPolicy` 中为各参与协议标记相同的范围，单路为 `MIXED_PAIR_V3_SINGLE_ROUTE_EXTERNAL_CALLBACK_FUNDING`，拆单为 `MIXED_PAIR_V3_ORDERED_ROUTES_EXTERNAL_CALLBACK_FUNDING`。此类报价假设 V3 回调由外部提供资金，未接入下文的 `mixed_executor`。请勿据此推断交易已可签名或广播。

Solana 的 finalized RPC 快照会保留已记录的停机缺口。历史交易回补的实时进度由 Parser 的 `history-status` 接口提供。

正常报价和免地址估算的 `quality.retainedAllocationScope` 披露进入分配器的路径顺序摘要、路径数量、整数网格、有效拆单上限及评估额度。路径摘要使用域内 JSON 哈希计算 `["xone-retained-path-order/1", orderedCandidateEdges]`，方向和代币连续性一并纳入。报价质量中的截断标志说明这次计算是否完成该网格的评估。

从 `quote-search-policy/196` 起，`searchPolicyLimits.finalCandidateRetentionPolicy` 披露最终候选裁剪顺序。先保留已测得的最佳整单路径和完整拆单组合。如果裁剪后缺少能独立完成整单的直达路径，且还有未被上述方案占用的名额，就用已测得的最佳可行直达替换最后一个可替换候选。ExactIn 比较整单到账，ExactOut 比较付款上限内的整单支出。这样在多跳毛收益仅略高时，直达路线仍有机会靠较低的执行费用胜出。只有一个名额时优先整单兜底。该规则不增加探测次数，也不保证找回在更早阶段被过滤的池。

从 `quote-search-policy/197` 起，`searchPolicyLimits.singleRouteCostSeedOrder` 披露有限计费预算下的整单评估顺序。扣除为拆单预留的名额后，如果首批整单至少能计费两次，且最佳可行直达排在这些名额之外，就把它移到毛额最佳路线之后。部分成交探测和超过 ExactOut 付款上限的直达不享受优先权。其余路线保持相对顺序。零费用界已能排除的路线可跳过计费，仍有未能计费的竞争方案时应检查报价中的预算截断原因。

从 `quote-search-policy/198` 起，最终裁剪会比较所有已测得的可行整单直达。小额试算领先的池在整单规模下可能落后。如果整单最优直达排在名额外，先替换已保留且可替换的整单直达中表现最差的一条，找不到时再用最后一个可替换名额。等额保留原顺序。毛额最佳整单和已选拆单组合继续受保护。ExactOut 只考虑能在付款上限内满足目标的直达。

整单候选的毛输出或所需输入达到保留路径的金额界，并且完整整数枚举超过评估额度时，纯金额排序可提前结束。`quality.allocationSearch.stoppedAtAmountBound` 标记此情形，`quality.objectiveBound` 给出该金额界和零差距。费用评分仍继续比较可行方案。

对同向使用已核对储备的标准 V2 池，ExactOut 会检查连续模型给出的整数输入下界。若全部输入都经过最优初始汇率路径的首池，先把首跳可得的中间币上限向下取整，再按最佳后续汇率估算输出上限。若有输入经过其他首池，则至少有一个最小单位要按其他首池中最好的路径汇率计算，包括并列最优的路径。两种上限都严格低于目标时，输入下界增加一个最小单位。证明只覆盖 `objectiveBound.scope` 指定的路径，提前结束时仍如实报告网格覆盖情况。

对具备有限流动性模型的独立路径，限时求解器按共同边际价格生成网格外整数分配，再逐跳复算实际成交并评估费用。模型涵盖原有储备型 V2，以及使用已验证 tick 窗口流动性上限的 Uniswap V3 和 Pancake V3。`quality.allocationSearch.offGridEvaluations` 报告已评估的网格外分配数量，`selectedOutsideGrid` 标记最终选中方案的位置。`exhaustiveWithinGrid` 仍表示配置网格的覆盖情况。

当报价带有 `selectedOutsideGrid` 且最终改选另一份有序方案时，原标记保留在 `quality.primaryOrderedPlan`，新标记按最终各路的卖出量或目标买入量重新计算。共享池合并后的执行步骤不适用有序拆单网格，此时从 `allocationSearch` 移除该标记，原标记随有序方案保留在 `quality.orderedExecution`。仅有共享执行可用时，原标记随数学基础保留在 `quality.sharedBasis`。

当本次搜索找到可行的整单单路径时，`quality.singleRouteBaseline.selectedRawImprovement` 返回选中方案相对该基线的带符号金额差，以最小单位的十进制字符串表示。ExactIn 减去基线毛输出，ExactOut 用基线所需输入减去选中方案的所需输入。正值表示原始金额改善，负值可出现在按执行费用排名的报价中。`quality.allocationSearch.configuredMaxSplits` 是配置上限，`maxSplits` 是由保留路径数量和有效分配粒度进一步约束的上限。

普通 EVM 的 `FAST` 报价已取得可比较的费用结果，且没有候选缺少可靠估值时，如果后续仿真资源繁忙，Router 会停止当前有序候选的计价。ExactIn 保留已计价方案中净到账最高的方案，ExactOut 保留含费支出最低的方案。已预留的共享路径搜索仍可继续。首次尝试即繁忙或费用无法可靠折算时，仍按毛额回退。

因繁忙截断时，`quality.costRanking.simulationBusyCutoff`、`simulationBudgetExhausted` 和 `simulationRetryable` 均为 `true`，`quality.budgetReasons` 包含 `SIMULATION_BUSY` 和 `PRICING_INTERRUPTED`。若此前某次仿真超时，还会列出 `SIMULATION_ATTEMPT_DEADLINE`。此类报价不会复用于下次相同请求。只有实际达到次数限制并截断时才报告 `SIMULATION_LIMIT`。

当报价采用费用排序且找到可计价单路径时，`quality.costRanking.optimizer.best_single_route.selected_improvement_token_units` 记录有序方案相对于单路径的改善量。共享前缀、共享后缀或共享路径图胜出后，这个字段仍描述原有序方案。

普通 EVM 有序拆单按本地执行费或含 Arbitrum 数据费估计的净额胜出时，若本轮有可比的已计价单路径，`quality.orderedSingleRouteComparison` 给出单路径计划、收付金额和费用。用 `singlePlanHash`、`selectedPlanHash` 查找两笔候选执行记录，分别核对 `singleExecutionHash` 和 `selectedExecutionHash`。对照摘要 `comparisonHash` 写入 `costs.sourceEvidence.orderedSingleRouteComparisonHash`，随费用绑定到报价 ID。ExactIn 的 `improvementAtoms` 为拆单净到账减去单路径净到账，ExactOut 为单路径含费支出减去拆单含费支出。比较只覆盖同一费用口径下本次已计价的方案。Arbitrum 的数据费沿用节点估计，实际支出以结算为准。

从 `quote-search-policy/195` 起，共享方案采用本地 EVM 执行费用排序且存在同条件可比单路径时，读取 `quality.sharedSingleRouteComparison` 查看最终对照。用 `singlePlanHash` 在 `quality.costRanking.candidateExecutions` 中查找对应执行，再核对单路径的收付、池顺序和费用。`selectionHash` 对应实际选中的共享交易。`comparisonHash` 覆盖比较记录中除自身外的字段，摘要也在 `costs.sourceEvidence.sharedSingleRouteComparisonHash` 中。

`improvementAtoms` 使用带符号十进制字符串。ExactIn 用共享方案扣费后到账减去单路径扣费后到账，以买入币最小单位计。ExactOut 用单路径含费支出减去共享方案含费支出，以卖出币最小单位计。正数表示多收或少付，负数表示少收或多付。比较范围限于同一快照下已在本地评估的单路径。即使最终报价通过 VERIFIED 校验，也不能据此认定对照路径通过独立验证。缺少可比证据时不展示差值。

`raydium-cpmm-legacy` 的报价适配器以 CP-Swap `e1b98ac0` 源码为基准，适用于经典 SPL Token。配置需提供旧部署的 ProgramData、部署 slot 和程序字节摘要。解析器要求创建者费用字段为空，使用同一 finalized Bank 的金库余额、费率和已计提费用。该 profile 提供 ExactIn、单池 ExactOut 和免地址多跳 ExactOut 估算。旧 `raydium-cpmm/archive-v1` 数据应按其原有布局读取。

新报价计算中若恰遇正常快照前进，Router 可在原请求期限内用新视图完整重算一次。重算需要相同的链、解析权威、writer epoch、canonical epoch、池范围和适配器版本，并核对区块和日志水位前进。相邻区块还须核对父哈希。回滚、下线及权威切换沿用原拒绝语义。`/metrics` 的 `xone_quote_refresh_retries_total` 统计触发的重算次数。

`VERIFIED` 需要当前链和固定块具备已配置的独立仿真。缺少所需验证时返回 `INDEPENDENT_SIMULATION_UNAVAILABLE`。构建前复核报价有效期、规范链锚点和原验证证据。通过 `GET /internal/quotes/{id}/evidence` 可核对计划及验证记录。

共享池报价的 `executionSelectionHash` 将选中的执行步骤与费用、验证证据绑定。核对 `quality.costRanking.executionSelection` 中的选择哈希、计划和执行块时，应使用实际选中的候选。计入执行费用后，其他候选可能优于最先生成的方案。交易费用证据可省略初始价格簿的版本号，此时排名必须明确记录版本 0 且价格簿哈希相同。

当 `quality.costRanking.optimizer.interrupted_candidates` 大于 0 时，相同请求会重新计算。即使快照不变，也要使用新响应的报价 ID 和证据。执行块被回退后，收到 `SNAPSHOT_REORGED` 应重新获取有效报价。

#### 核对共享 V2 路径图的拆单质量

从 `quote-search-policy/194` 起，报价的 `quality.sharedSearch` 按 `sharedPrefix`、`sharedSuffix`、`sharedDag` 分列搜索工作量。每一列的 `attempts` 是实际尝试次数，包括没有得到可行解或最终被去重的尝试。其余计数是所有这些尝试的合计。策略上限适用于单次尝试，不能用合计值直接判断是否截断。

| 计数 | 单次上限与含义 | 发生截断时的原因码 |
|---|---|---|
| `branchEvaluations` | 最多 256 个分支评估单位。有序网格还计入合并段。大额分支网格最多分 32 份 | `SHARED_BRANCH_LIMIT` |
| `integerReplays` | 最多 64 次，包含探索尚未完成的分配前缀 | `SHARED_DAG_INTEGER_LIMIT` |
| `refinementReplays` | 最多 32 次精调重放，包含未能结算的尝试 | `SHARED_DAG_REFINEMENT_LIMIT` |

只要有一次尝试因次数上限裁剪工作，所属模板的 `branchTruncated`、`integerTruncated` 或 `refinementTruncated` 就会标记该原因。查看 `quality.budgetReasons` 可区分次数上限与 `SHARED_REFINEMENT_DEADLINE` 超时。未运行共享搜索的估算不提供这些计数。

`searchPolicyLimits.sharedV2DagIntegerSearch` 说明小额订单的整数枚举上限。订单不超过 32 个原子单位时最多枚举 64 次，遇到分叉较多的图也可能提前用尽次数。没有完成枚举时，优化器还会在时间允许的范围内优化分支并精调分配。`searchPolicyLimits.sharedV2DagRefinement` 单独披露精调策略及最多 32 次完整重放的限制。

精调轮流选择分叉，在两个方向上分别调整转移量。ExactIn 按最终到账比较，ExactOut 按满足输入上限的实际付款比较。每次改善后按实际结算更新各分叉的权重。中途耗尽预算时只保留已经完整重放的有效候选。费用排序另行比较可执行方案，以上次数都不能用来推断全局最优。

从 `quote-search-policy/199` 起，共享路径图候选使用 `xone-shared-v2-dag/7`。对可以分开计算、最终汇合到同一代币的嵌套二分支，优化器把串联池的连续曲线组合起来，用两条并联分支的等效储备估计分流位置。分支初始价格不同或逐跳取整时，估计可能有偏差。最终金额始终由完整路径按整数重放确定。

在 `dex-router` 目录运行 `cargo test --locked -p xone-optimizer --test dag_refinement_oracle -- --nocapture`，可查看五池图在分支等深和不等深时的双向报价、穷举最优值、相差的原子单位数和搜索计数，并复查付款上限很紧时能否找到可行方案。

#### 独立复现有序拆单

在仓库根目录准备一次固定合约和依赖清单。若尚未缓存 Uniswap V2 原件，先执行 `python3 integration/tools/ci/evm-execution-fetch.py`。

```sh
python3 integration/tools/ci/prepare_router_evm.py
```

以下命令在 `dex-router` 目录运行。独立构建时随服务分发已准备的 `test/fixtures/evm-execution`，保留目录层级。npm 安装使用锁定的 ethers 5.8.0、Ganache 7.9.2 和 solc 0.8.26。回放在进程内部署原合约并校验输出，无需访问主网。

```sh
python3 -B test/tools/install_evm_runtime.py
cargo test --locked -p xone-execution-plan --test ordered_v2
```

跨服务的大额和费用网格继续使用 `integration/tools/ci/ordered-v2-split-replay.cjs`，两个入口共用同一回放实现。

#### 本地复现共享池 VERIFIED

在仓库根目录运行下列命令。需要已安装的参考合约依赖、Python 3.11、Go 和 Rust 工具链。示例生成两种金额模式下的共享前缀报价，并在独立本地 Geth 中回退执行块。价格来自测试数据，全程无需签名或广播交易到公网。

```bash
out=$(mktemp -d "$PWD/integration/artifacts/local/verified.XXXXXX")
go -C integration/tools/reference/singleton-advanced/receipt-node build -mod=readonly -o "$out/geth" .
(cd dex-router && cargo build --locked -p xone-quote-api --example evm_dynamic_fee_harness)
node integration/tools/ci/ordered-v2-split-replay.cjs "$out/prefix.json" --compare-prefix
for scenario in refresh interrupted; do
  python3.11 integration/tools/acceptance/ordered_split_http.py "--shared-geth-$scenario" prefix \
    dex-router/target/debug/examples/evm_dynamic_fee_harness "$out/prefix.json" "$out/$scenario" "$out/geth"
done
node frontend/test/verified-quotes.mjs "$out/refresh"
```

`refresh` 将有序分配限制在四个网格方案内，检查统一接口和旧接口能否复用完整定价的结果。`interrupted` 保留网格外搜索，检查部分定价中断后的重算。共享后缀使用 `--compare-shared-exact-in` 和 `suffix`，共享路径图使用 `--compare-dag` 和 `dag`。

一个 Router 可在 `simulation.evm_profiles` 中按 `chainKey` 配置最多八个 EVM 仿真配置。每条链填写 `state_file`、`allowed_targets`，并可设置独立的 `native_valuation`。`cancun_verified` 启用该链的 Cancun 报价验证，`cancun_rpc_state` 启用同链 RPC 状态刷新。使用多链配置时，将顶层 `allowed_targets` 设为空数组，其余单链仿真字段留空。报价、仿真、构建及费用排序沿用报价所属链的配置。配置多条链后，原生币估值发布和重载的内部接口需要查询参数 `chainKey`，例如 `?chainKey=evm%3A1`。

本地 `revm-fixture` 可以使用单独的 EVM 仿真进程入口，减少每次校验可执行文件时读取的字节数。默认省略 `simulation.evm_worker_sha256`，继续由 Router 自身处理单次仿真。启用时在 `dex-router` 目录运行以下命令。

```sh
cargo +1.90.0 build --release --locked -p dex-router --bin dex-router \
  -p xone-simulation --bin xone-evm-worker
shasum -a 256 target/release/xone-evm-worker
```

将同一版本的两个文件放在受信任的部署目录，只允许发布方写入。在 Router 配置中把 `simulation.evm_worker_sha256` 设为上述构建产物的 64 位小写十六进制摘要字符串。构建目标组合变化时，即使源码相同，程序摘要也可能变化。请从实际发布的文件计算摘要。该字段作用于所有本地 EVM 配置。文件名固定为 `xone-evm-worker`，与 Router 可执行文件同目录。显式配置后，缺少文件、符号链接、无执行位或摘要不一致均会阻止加载。更新程序时同步更新摘要并重启。每次执行仍核对程序摘要、子进程返回的身份和执行结果。

在 Unix 上显式固定独立仿真程序摘要后，Router 可在准备无签名、无交易准备载荷的报价请求时并行计算程序的完整 SHA-256。两项均成功后，启动前还会复核设备号、inode、文件模式、大小及状态变更和修改时间。子进程独立计算自身的完整 SHA-256，普通报价可用一个额外线程将计算与仿真并行，线程创建失败时回退到串行。子进程取得摘要后才输出结果，Router 核对返回的摘要后才接受结果。

如需减少逐次校验的文件大小，可单独用 `evm-worker-size` 构建仿真程序。此配置启用全程序链接时优化并移除符号，默认 `release` 构建保持不变。构建时间、文件大小及报价延迟因平台而异，请在目标平台对照实测。

```sh
cargo +1.90.0 build --release --locked -p dex-router --bin dex-router &&
  cargo +1.90.0 build --locked --profile evm-worker-size -p xone-simulation --bin xone-evm-worker &&
  stage=$(mktemp -d target/evm-stage.XXXXXX) &&
  cp target/release/dex-router target/evm-worker-size/xone-evm-worker "$stage/" &&
  shasum -a 256 "$stage/xone-evm-worker"
```

从 `$stage` 一起发布这两个文件，按最终部署的 `xone-evm-worker` 摘要设置 `simulation.evm_worker_sha256`。如有签名等改变文件内容的步骤，请在完成后重新计算摘要。

共享路径按零费用时的最优可能结果排序。相邻两条受支持的候选在当前报价方向上界相同、剩余尝试至少两次且能一次取得两个空闲许可时，Router 可以并行仿真，按原顺序汇总。每条路径独立校验程序、执行证据和费用。单许可或预算不足时仍按原顺序逐条判断。

开启 RPC 状态刷新时，Router 对模板外的付款人、收款人和后继块手续费接收方按源块哈希请求账户证明，并校验所用字节码的哈希。报价、复核和构建使用同一源块状态根。状态文件仍需覆盖执行实际读到的合约存储，包括代币余额、授权与池状态的相应槽位。

Arbitrum One 可在 `simulation.backend` 为 `revm-fixture` 时设置 `simulation.arbitrum_fee_rpc_url`。地址须在 `evm:42161` 的 `rpc_urls` 中，多链模式还需该链对应的仿真配置。启用候选比较时配置该链的 `native_valuation` 和正数 `candidate_cost_max_plans`。节点会收到候选的调用方、目标和交易数据，请选用获准处理这些信息的节点。默认不发送这类费用请求。

Router 在报价源块调用 [NodeInterface.gasEstimateL1Component](https://github.com/OffchainLabs/nitro-contracts/blob/main/src/node-interface/NodeInterface.sol)，将返回的 L1 对应 gas 单位乘以 L2 基础费，得到 `costs.l1DataNative`。本地执行的付款人净扣款仍记在 `payerNetNativeDebit`，加上数据费估计后记在 `estimatedPayerNetNativeDebit`。合计值按目标币价换算一次，ExactIn 比较扣费后到账，ExactOut 比较含费支出。范围 `LOCAL_EVM_WITH_ARBITRUM_L1_ESTIMATE` 只表示本地执行与源块数据费估计，不能用作实际账单或下一块费用保证。缺少有效证据时不将单独的本地执行费作为该链的净额排名依据。

Arbitrum One 的 V3 本地估算使用独立的 `execution_environment.fork` 值 `arbitrum-one-v3-local`，只接受 `evm:42161` 上未签名的普通 V3 换币。状态来自 L2 区块 H，执行头为其直接后继 H+1，两块可以同秒。两个高度都使用 RPC 区块号。`prevrandao` 字段填写后继头的原始 `mixHash`，按 [Nitro 头部格式](https://github.com/OffchainLabs/go-ethereum/blob/master/core/types/arb_types.go)读取其中的 L1 高度供合约的 [区块号指令](https://docs.arbitrum.io/build-decentralized-apps/troubleshooting-building)使用。省略 `excess_blob_gas` 和 `parent_beacon_block_root`，历史区块哈希列表留空。

此模式以 REVM Shanghai 指令集执行支持的标准合约，并按输入状态核对余额、授权和成交量。它没有运行完整的 [ArbOS](https://docs.arbitrum.io/how-arbitrum-works/inside-arbitrum-nitro)，不能证明排序器状态、原生预编译行为或实际 Nitro 收费。使用 `FAST` 报价和本地仿真查看结果，不能据此签发 `VERIFIED`。

#### 复跑 Arbitrum One V3 本地估算

在仓库根目录执行。需要 `integration/.runtime` 下的 `stable-reference` 与 `v3-sdk-oracle` 依赖，以及可导入 Solders 的 Python 3.11。单元测试使用从归档区块 528150485 和 528150486 提取的[连续区块头字段](test/fixtures/evm/arbitrum-one-v3-local.json)。HTTP 回放另用 Ganache 部署原版 Factory、Pool、SwapRouter 和测试代币，使用本地模拟费用节点及测试价本。输出目录必须尚未存在。

```bash
cargo test --manifest-path dex-router/Cargo.toml --locked -p xone-simulation -p xone-quote-api --lib arbitrum
cargo build --manifest-path dex-router/Cargo.toml --locked -p xone-quote-api --example arbitrum_v3_harness
out=$(mktemp -d)
node integration/tools/acceptance/arbitrum_v3.cjs "$out/replay" dex-router/target/debug/examples/arbitrum_v3_harness
```

查看 `$out/replay/report.json` 中的 `rows`。单池基线使用 3000 档。双池测试在同一快照中加入 500 档，两池起始价格和流动性相同，限制为单路径。每个方向分别固定输入或输出 85000 个原子单位，先让两条路径的数据费相同，再只提高 500 档的数据费。每种费率设置重启一次本地 API，避免命中上次的报价缓存。

回放逐笔核对两池询费时使用的交易数据，在每笔执行后恢复 Ganache 快照。执行费按交易回执的 Gas 用量乘以测试指定的 Gas 单价，加入模拟数据费后按签名测试价本换算一次，向上取整。[独立整数计算](../integration/tools/acceptance/arbitrum_v3_oracle.cjs)核对两条路径的兑换量、净额和获选计划。此对照只适用于给定价格区间内的两条直达路径，不能证明拆单最优或主网实际支出。

#### 构建本地模拟的 Uniswap V3 交易模板

查看 `GET /v1/quote-options` 的池级 `execution.v3LocalBuild`。使用带付款人、收款人的有效交易报价，向 `POST /v1/quotes/{id}/build` 单独提交 `{"checkV3LocalSimulation":true}`。此模式复用当前报价选中的标准 Uniswap V3 路径，按所配原版 SwapRouter 在本地执行。它不能与共享候选、独立节点核验、Base 双池或 LFJ 构建参数合用。已通过 VERIFIED 的报价沿用原有构建路径，需要签名的 OP 历史仿真另行处理。

核对返回的 `transaction`、`transactionContext`、`routeLimits` 和 `approvalForMaximumInput`。ExactOut 的实际扣款与最高许可扣款可能不同。本地执行使用所配状态和费用模型，未复查最新区块。模板保持 `ready: false`，不签名、不广播。

管理员可在报价有效期内核对外部钱包已签名的交易。仅当选中池的 `execution.v3SignedCheck` 为真时，向同一个构建端点同时提交 `checkV3LocalSimulation: true` 和 `checkV3Signed` 对象。对象包含原模板的 `buildHash`、已签字节的 Keccak-256 哈希 `transactionHash` 和十六进制原文 `signedTransaction`。原文可用于广播，请仅向受信任的 Router 提交，关闭代理和应用的请求体日志。不要在命令行或工单里粘贴原文。

服务端按报价重新构建模板，校验交易类型、链、签名人、nonce、Gas、收款合约、金额与完整 calldata。支持 EIP-155 保护的传统交易和空访问列表的 EIP-1559 交易，签名字节不超过 128 KiB，同时受 API 请求体限制。核签成功时返回报价 ID、模板摘要、交易哈希、付款人和核验标志。该接口不会广播交易或提升生产准入。核签不代表余额、授权或行情在提交时仍然有效。

注意 Router 的本地配置在令牌与租户均为空时将请求视为管理员。请在对外提供服务前配置访问控制，勿将无鉴权的测试配置用于公开服务。

沿用上节的构建及依赖。在仓库根目录运行以下命令，复验单池和双池拆单的两个方向。浏览器检查需要 Playwright 和 Chrome。

```bash
out=$(mktemp -d)
for mode in build build-split; do
  node integration/tools/acceptance/arbitrum_v3.cjs "$out/$mode" dex-router/target/debug/examples/arbitrum_v3_harness "--$mode"
  node frontend/test/v3-witness.mjs "$out/$mode"
  node frontend/test/v3-build-browser.mjs "$out/$mode"
done
```

查看每条记录的 `build.wallet`。回放在隔离的 Ganache 快照上挖空块，等基础费降到模板单价以内，再由钱包复核逻辑查询余额、授权和代码，调用原版 SwapRouter。执行结果与独立编码的逐腿金额比较，结束后恢复快照。创世哈希、区块高度偏移和报价块基础费来自测试配置。适配器核对区块哈希后按高度读取，未验证公共节点的 EIP-1898 支持。浏览器另用模拟钱包检查正常流程和异常响应。

核账回放在独立快照上使用同一模板。比较 `build.wallet.success`、`reverted`、`multiSuccess` 和 `multiReverted` 的扣款、到账、未用额度和 Gas 费。多交易分支中，另外两个测试账户在兑换前向付款人转入 7 个卖币原子单位，在兑换后向收款人转入 11 个买币原子单位。回滚分支预先抬高收款余额，触发测试代币的溢出保护，同时留出接收额外转账的空间。

浏览器用回放生成的 `*-receipts.json` 复查目标交易，覆盖按块读取和逐笔读取回执。Ganache 的逐笔回执会从零开始给日志编号。测试适配器用 `eth_getLogs` 读取整块，逐条核对其余字段后使用全局序号，`indexPairs` 记录原序号和全局序号。仅限隔离的 Ganache 测试账户和标准 Transfer 事件，不证明公共节点支持、Nitro 结算或最终性。

双节点回放将成功和回滚快照作为同笔交易的两条分支，使用模拟的 `latest` 和 `finalized` 标签。查看 `v3-witness.json` 中的标签落后、重新收录、回执消失和节点分歧场景。该回放未访问外部节点。

#### 在隔离链上执行浏览器下载的已签交易

在上节相同环境中运行以下命令。需要可用的 Playwright 和 Chrome。两个模式都只使用进程内的 Ganache 测试账户和回环 Router。

```bash
out=$(mktemp -d)
for mode in live-build live-build-split; do
  node integration/tools/acceptance/arbitrum_v3.cjs "$out/$mode" dex-router/target/debug/examples/arbitrum_v3_harness "--$mode"
  node frontend/test/v3-witness.mjs "$out/$mode"
  node frontend/test/v3-build-browser.mjs "$out/$mode"
done
```

浏览器复用同一轮 Router 生成的报价，向运行中的本地 Router 请求构建和核签。浏览器钱包接口连接隔离账户。页面只请求签名，由独立测试程序读取下载内容，把同一份原始字节送入本地虚拟机。对照成交和回滚分支的交易哈希、收付款余额以及实际 Gas 费。测试过程中不要连接个人钱包或使用真实资金。

下载文件读取后删除。回放数据仍含可重建测试交易的签名分量 `v/r/s`，仅供本地验收。重复提交检查覆盖交易出块后的串行重试，并发派发仍需单独验证。

#### 复跑双池拆单与预算截断

从 `quote-search-policy/200` 起，`searchPolicyLimits.v3FeeRounding` 披露双池取整策略。两条独立单跳路径都使用 Uniswap V3 或 Pancake V3 时，优化器保留连续曲线给出的首个拆单比例，再检查每条腿附近两个手续费取整边界。ExactIn 直接调整输入量。ExactOut 先按当前价格和流动性估计扣除手续费后进入池子的输入量，再从边界反推可分配的输出量。另一条腿承接余量。

从 `quote-search-policy/205` 起，`centerPolicy` 和 `maxActiveCentersPerPair` 披露优先试算的拆单中心。每对池最多新增一个按当前活跃流动性、价格和费率计算的等边际分配。优化器先试该分配及其附近的手续费边界，再试原上界曲线给出的分配。若活跃流动性无法给出两腿都非零的拆分，仍以原中心检查边界。

每对池最多检查四个手续费边界，最多补充两个估计毛额更好的邻近候选。跨越初始化 tick 时，实际流动性可能变化。估计值只用于挑选候选，实际报价仍按完整路径重放，并与其他方案共用原有的仿真预算。用于证明金额上界的曲线保持不变。

从 `quote-search-policy/206` 起，`searchPolicyLimits.v3ActiveRouteSplit` 披露多池和多跳的拆单策略。含 Uniswap V3 或 Pancake V3 的独立路线集合可按当前活跃流动性组合逐跳曲线。每个集合最多考虑 32 条路线，最多新增两个分配方案，保留原上界曲线给出的候选。恰好两条单跳普通 V3 路线仍使用上面的双池策略。新候选沿用整单评估预算和最大拆单数，实际成交量按池逐跳重算。

从 `quote-search-policy/207` 起，`searchPolicyLimits.v3ActiveSharedSplit` 披露共享前缀或后缀的拆单策略。两条分支按当前活跃流动性估算等边际分配。ExactIn 共享前缀、ExactOut 共享后缀时，还要通过共享段换算分支金额。若分支或参与换算的共享段包含 Uniswap V3 或 Pancake V3，先尝试活跃流动性方案，再保留原窗口上界候选。共享曲线搜索合计最多考虑 4 对路线，每对按两种执行顺序及相邻原子金额最多新增 4 个方案。计入原有候选，`sharedCurveSeeds.maxProposalsPerPair` 的总上限为 8。整单评估沿用原预算，按执行顺序更新同一物理池的状态。

沿用上面的依赖和构建产物，在仓库根目录执行。

```bash
out=$(mktemp -d)
node integration/tools/acceptance/arbitrum_v3.cjs "$out/split" dex-router/target/debug/examples/arbitrum_v3_harness --split
node integration/tools/acceptance/arbitrum_v3_split_bound.cjs "$out/split/report.json" > "$out/bound.json"
```

两池的流动性各为 10⁹，固定输入或输出 3000000 个原子单位。初始网格分成四份，允许网格外调整。先给整单和拆单相同的数据费，再单独提高拆单数据费，最后恢复相同数据费并把候选仿真次数从 16 降为 1。每个场景均核对逐腿 Swap 日志、余额差、计划费用及前端预算提示。达到次数上限后还有候选被中断时，结果会列出 `SIMULATION_LIMIT` 和 `PRICING_INTERRUPTED`。

`report.json` 比较实际执行过的候选净额。`bound.json` 利用各池兑换量的单调性，按区间排除无法改善当前毛额的分配，覆盖从 0 到 3000000 的整数分配。`selected` 是报价选中的方案，`bestExecuted` 是已执行候选中毛额最佳的方案，`gapAtoms` 为其与全部分配毛额最优值的差。费用可能使毛额较差的方案胜出，未执行的分配没有实测 Gas，不能据此推断全局净额最优。

#### 复跑仿真繁忙与恢复

在仓库根目录执行，依赖同上。脚本只在回环地址启动服务。控制仿真名额的接口只编入 Rust 测试程序。

```bash
out=$(mktemp -d)
(cd dex-router && cargo build --locked -p xone-quote-api --example arbitrum_v3_harness)
(cd dex-router && cargo test --locked -p xone-quote-api --lib --no-run --message-format=json-render-diagnostics) > "$out/build.jsonl"
driver=$(python3.11 - "$out/build.jsonl" <<'PY'
import json, sys
rows = map(json.loads, open(sys.argv[1]))
binary, = [r["executable"] for r in rows if r.get("executable") and r["target"]["name"] == "xone_quote_api" and r["profile"]["test"]]
print(binary)
PY
)
node integration/tools/acceptance/arbitrum_v3.cjs "$out/busy" dex-router/target/debug/examples/arbitrum_v3_harness --busy "$driver"
node integration/tools/acceptance/arbitrum_v3.cjs "$out/refresh" dex-router/target/debug/examples/arbitrum_v3_harness --refresh "$driver"
node integration/tools/acceptance/arbitrum_v3.cjs "$out/reprice" dex-router/target/debug/examples/arbitrum_v3_harness --refresh-reprice "$driver"
node integration/tools/acceptance/arbitrum_v3.cjs "$out/reorg" dex-router/target/debug/examples/arbitrum_v3_harness --reorg "$driver"
node integration/tools/acceptance/arbitrum_v3.cjs "$out/reorg-state" dex-router/target/debug/examples/arbitrum_v3_harness --reorg-state "$driver"
```

测试程序在第三次费用查询返回前排队占用唯一仿真名额。第四次尝试遇到繁忙时，报价要保留已计价候选中净额最优的方案。释放名额后，在原报价有效期内向同一服务重发相同请求，核对请求摘要、快照视图、报价标识以及重新发出的询费。查看 `$out/busy/report.json` 中的 `busy` 和 `recovered` 两组记录。恢复后仍有六次仿真上限。此场景单独验证名额争用，未要求后台任务先超时。

`--reorg` 在 Ganache 上回退到共同父块，生成同高度、不同哈希的两个分支。旧分支第二次询费尚未返回时，测试驱动向状态副本应用 `REORG_BEGIN`。在途报价必须返回 409 和 `QUOTE_STATE_CHANGED`。重组期间重发必须返回 503 和 `CHAIN_NOT_READY`，旧头仅用作诊断水位。应用 `REORG_COMMIT` 后，同一请求必须在新分支比较两个池，下一次请求复用新报价。检查 `$out/reorg/report.json` 及同目录的错误和报价原文。此场景使用本地记录直接驱动副本，未经过 Kafka。

在 `--refresh-reprice` 场景中，两个池在父块的模拟 L1 发布费用均按 321 个 gas 计算。切换到子块后，500 费率池改按 250,000 个 gas 计算。首次请求只剩一次仿真，返回 500 池的临时报价。第二次请求完整比较两个池后应改选 3000 池，第三次应复用第二次的报价。三次请求结束后再用本地合约回放核对费用及整数金额。`$out/reprice/report.json` 的 `fresh` 记录列出两个候选的毛额、费用和净额。

`--reorg-state` 在同一共同父块回退后由独立的交易账户经 Router 在 500 费率池成交 2e9，交易本身生成唯一的新块，因此新块与旧块同高、同父、异哈希。四组双向 ExactIn、ExactOut 请求均先检查旧分支在途询费收到 409 `QUOTE_STATE_CHANGED`，重组中重发收到 503 `CHAIN_NOT_READY`，提交后再比较新分支并复用新缓存。旧、新分支上的两池均由原版合约独立执行，逐项核对生产候选的毛额、费用、净额和获选池。被生产剪枝的候选还要证明即使零费用也不占优，并要求至少一组获选池改变。报告中记录两分支块哈希、两池候选、旧应选池、新实选池和净额。设置 `XONE_ARB_REORG_STATE_SELFTEST=stale` 会故意用旧分支结果替换新分支对照，预期脚本失败。

`--refresh` 模式从本地 Ganache 连续采集父块和空子块，在第 2 次父块询费返回前安装子块基线。每个方向的 ExactIn、ExactOut 各启动一次独立服务。单次请求最多仿真 3 次，父块已用 2 次，子块只能再用 1 次。向同一服务立即重发请求时应重新比较子块的两个池，再次重发应命中缓存且没有新增询费。`$out/refresh/report.json` 保留费用查询轨迹和报价标识，原始报价另存于同目录。该模式使用仅在测试构建中启用的后端切换和模拟的 Arbitrum 费用。

状态文件可用 `v3_executor` 绑定原版 Uniswap V3 SwapRouter。填写 `target`、`code_sha256`、`factory`、`factory_code_sha256` 和按代币地址索引的 `token_code_sha256`，并将 `target` 列入所属链的 `allowed_targets`。状态文件需覆盖调用方、收款结算涉及的账户、执行块费用接收方以及 Router、工厂、池和代币的相关代码与存储。该入口在支持的 Cancun、Prague 或 Osaka 后继块上执行标准 ERC-20 的同工厂 ExactIn 和 ExactOut。拆单使用原版 `multicall`，各腿按计划顺序执行，最多八腿且每腿最多八跳。`routeLimits` 按腿列出整数化的最大输入和最低输出。调用方需要现有授权，`VERIFIED` 报价还需规范节点复算同一笔交易的结算、日志和费用。 [SwapRouter 接口](https://github.com/Uniswap/v3-periphery/blob/main/contracts/interfaces/ISwapRouter.sol) · [Multicall 实现](https://github.com/Uniswap/v3-periphery/blob/main/contracts/base/Multicall.sol)

Ethereum 主网的 Prague 历史区间可在 `evm:1` 配置 `prague_verified` 和可选的 `prague_rpc_state`。状态文件需声明 `prague` 执行环境，并提供 Beacon Roots 和历史哈希合约在源块的状态。支持已有 V2 有序和共享执行模型。Router 在本地重放前应用两项系统写入，独立节点验证沿用同一源块与规范后继块。 [Prague 执行规范](https://ethereum.github.io/execution-specs/src/ethereum/forks/prague/index.html) · [历史哈希系统合约](https://eips.ethereum.org/EIPS/eip-2935)

Ethereum 主网 Osaka、BPO1 和 BPO2 使用声明 `osaka` 的状态文件，并在 `evm:1` 配置 `osaka_verified` 和可选的 `osaka_rpc_state`。同一执行器按后继块时间选择 blob 参数，核对父块到后继块的 excess blob gas 转换，并执行 Osaka 的交易 Gas 上限、`CLZ`、`MODEXP` 及 P-256 规则。 [Osaka 执行规范](https://ethereum.github.io/execution-specs/src/ethereum/forks/osaka/index.html) · [BPO 生效时间](https://blog.ethereum.org/2025/11/06/fusaka-mainnet-announcement) · [Blob 费用转换](https://eips.ethereum.org/EIPS/eip-7918)

`mixed_executor` 绑定 [MixedV2V3Swap](evm/MixedV2V3Swap.sol)。部署时传入固定的 V2 和 V3 工厂。状态文件配置 `target`、`code_sha256`、`v2_factory`、`v3_factory` 和 `token_code_sha256`。工厂配置各含 `address` 和 `code_sha256`，摘要取自对应部署的运行时代码。将执行器目标加入该链的 `allowed_targets`，并在源状态中提供两家工厂、所触及的池、标准 ERC-20 及钱包账户。混合订单最多八腿、每腿最多八跳，V2 池需要完整的标准 Pair 状态且链上余额和储备相等。ExactIn 使用整单最低到账，ExactOut 使用整单最大付款。已配置的原版单协议执行器优先承载它支持的同构路线。

Polygon PoS 和 Avalanche C-Chain 的标准 ERC-20 V3 SwapRouter 本地执行分别使用 `polygon-v3-local` 和 `avalanche-v3-local`。仅配置 `v3_executor`，绑定本链创世哈希、源块状态根、基础费及直接后继块环境。两种模型只运行 Shanghai 指令子集，不接受 Ethereum 的信标根或 blob 字段。模板带有 `sourceAnchor` 和 `executionEnvironment`，可供钱包核对节点与报价快照。该范围不含 Bor 或 Coreth 的完整状态转换，不提供 VERIFIED 或主网最终性保证。

在固定历史 OP Mainnet 或 Base 状态中，`v3_executor` 和 `mixed_executor` 可与 `op_attributes_calldata` 一起使用。仿真要求与当前报价绑定的完整签名交易，以及状态文件中的费用角色账户和原生属性。构建响应给出待签名模板和费用预留。签名仿真可取得实际执行费、数据费和适用的 operator fee，权限级别为历史本地执行。

对原版 V3 SwapRouter 使用 `checkV3LocalSimulation` 时，这两条链要求提供源块状态根、基础费和 OP 属性。模板的 `chainFeeCompleteness` 为 `AWAITING_SIGNED_ENVELOPE`。检查 `preSignatureFeeReserve` 中执行费、L1 数据费和运营商费上限，付款人余额必须覆盖总上限。此时还没有已签交易的执行结果。

管理员使用同一报价和模板摘要提交 `checkV3Signed` 后，Router 核验签名和调用内容，再从源块状态按指定后继块环境本地执行。返回的 `opFees` 绑定签名交易字节和费用属性摘要。只有实际收付、授权、费用和预留约束均通过时才返回核签结果。该入口不会广播，也不把历史证据升级为当前链上的成交证明。

历史 OP Mainnet 和 Base 也可用 `split_executor` 对标准 V2 的顺序拆单执行同样的签名费用审计。状态文件须提供拆单执行器、Router02、池、代币及所需账户状态，付款人须已有授权。ExactIn 和 ExactOut 都核对池的实际执行顺序、逐腿到账和付款人余额，再使用实测链费参加同快照比较。

配置标准 V2 共享后缀执行器时，`POST /v1/quotes/{id}/build` 可接收报价 `quality.sharedSuffix.candidateHash` 对应的 `sharedSuffixCandidateHash`。服务按报价快照重放选中的 ExactIn 或 ExactOut 候选，校验授权和成交后返回绑定报价、候选、仿真证据和 calldata 的未签名交易模板。模板的权威为 `PROVIDED_LOCAL_STATE`，`ready` 和 `verified` 均为 `false`。

配置费用比较及共享执行器后，经本地独立仿真且在费用后目标上胜出的共享前缀、后缀或 DAG 可用于 `INDICATIVE` 报价。获准的共享方案发布实际金额、滑点限额、费用及 `executionSelectionHash`。`routes` 按 `routeKind` 返回有序执行步骤，每步包括 `inputFromSteps` 和 `poolStateFromSteps`。`planHash` 关联原有序方案，原金额、路线和金额比较可在 `quality.orderedExecution` 核对。共享方案的 `quoteId` 绑定最终 `executionSelectionHash`。默认仿真和构建使用所选方案，客户端也可传入 `executionSelectionHash` 固定选中的绑定。

`VERIFIED` 按已审计的费用后目标验证原有序方案、最多两个有序备选及最多四个共享方案。同等费用后目标和实际金额时优先验证有序方案。每次验证为后续候选保留时间，普通验证失败可继续尝试后续候选。规范链或价格簿在途变化会中止请求。`quality.verifiedExecutionSearch` 记录实际尝试、预算截断和获准方案。获准的有序备选重新绑定报价 ID、计划、整笔费用及每跳结算，初选方案的比较证据保留在 `quality.primaryOrderedPlan`。

未开启候选费用比较或缺少可靠换算时，`VERIFIED` 仍按 ExactIn 到账量或 ExactOut 所需输入比较最多两个有序备选及最多四个共享方案。获准的共享方案在报价 ID 中绑定实际执行选择，默认仿真和构建复验同一方案。独立节点确认的 EVM 执行费以原生币最小单位披露。报价币种净额保持未知。

只有共享执行器支持某组路径时，`VERIFIED` 可直接验证共享候选。响应以 `quality.orderedExecutionAvailable: false` 标明有序执行的可用性，数学基础保留在 `quality.sharedBasis`。仿真与构建沿用核准的共享绑定。

内部状态源由本项目配置的journal.source_urls指定。开发源使用同一个内部测试凭据；生产多租户/隔离凭据和Kafka尚未接通。跨项目联调工具会自动生成临时凭据。

配置历史 OP 仿真、授权原生币估值和至少两个候选的比较预算后，先用 `POST /v1/quotes/{id}/simulate` 的 `signedOpTransaction` 为各候选保存同一快照的签名仿真结果，再调用 `POST /v1/quotes/{id}/compare-signed-op`，请求体为 `{"alternateQuoteIds":["<其他报价 ID>"]}`。各报价须有相同的调用方、收款方、买卖币、滑点和订单金额约束。结果返回 `preferredQuoteId`、逐候选费用、交易与回执摘要及 `comparisonHash`。范围为请求列出的本地已签名交易的链费，授权或资金准备等额外操作另行评估。

### Solana 签名交易提交前复算

管理员显式确认提交一笔新交易时，Router 先验证钱包签名及其与准备消息、报价和未签名模拟证据的绑定。随后用准备时的账户和原程序重新执行签名交易。单池和多段路线都须通过核对，包括实付、实收、网络费、计算量、执行后账户摘要及适用的路由约束。复算失败时不会将签名交易发给 RPC。仅核签接口不会触发提交。

本地执行通过后仍须按节点当前状态复查区块哈希、费用、账户和带签名的 RPC 模拟。提交意图先持久化，随后尝试发送一次。提交响应丢失时，请按原签名查回执。不要改用另一个交易或重复广播来确认上一次是否成功。

第 5 版提交日志使用 `xone-solana-fee-preflight/2`。带签名的节点模拟通过后，Router 以模拟返回的槽为下限，向同一节点重新查询区块高度和最近区块哈希的有效性。高度不得倒退或超过交易的最后有效高度。回执的 `feePreflight.finalBlockhashValidity` 保存第二次观察，`minimumSendContextSlot` 取本次观察到的槽，用于发送和后续查询。该下限不能证明两次观察来自同一 Bank。

写入提交意图后，若报价已过期或原视图已失效，Router 跳过发送，返回 `UNKNOWN`、`sendAttempted: false` 和 `localSendSkipped`。即使后续查到了外部提交的成交记录，仍保留本机跳过发送的原因。请按原签名复查，不能由此判断外部钱包是否发送。旧日志继续按原版本读取，不补造第二次观察。

第 5 版日志在追加和启动恢复时都核对交易状态、确认级别和观察槽。成交时按原准备记录复核实付、实收和限额，重算费用与净额。失败时核对指令错误、付款人余额差、网络费与回滚声明，失败费用不计入成交。即使日志摘要匹配，字段相互矛盾也会导致拒绝写入或恢复。日志未保存完整 RPC 余额原件，离线复算只能验证已存字段的一致性，独立核账仍需原始链上记录。

同一 Router 接收并发提交时，每个请求仍须通过管理员鉴权、配额和明确确认。签名、报价、准备摘要、模拟证据和交易字节都相同的请求共享一次复算、节点预检及发送结果。等待请求不额外占用执行名额，每笔最多同时等待 64 个请求，超限返回 HTTP 429 和 `SUBMISSION_BUSY`。同一签名若绑定条件不同会直接拒绝。

取消等待请求不会取消原提交。首个处理请求中断时，仍在等待的请求会收到 HTTP 422 和 `TRANSACTION_SUBMISSION_INTERRUPTED`。该错误不能说明节点是否已收到交易。请先按原签名查询回执。若中断时已写入 `SUBMITTING`，重启后相同提交仍返回原记录，不会再次发送。此机制只协调共用同一日志实例的请求。

共享回执日志上限为 16 MiB，计入每条记录的换行符。每次追加都按写入后的状态核算空间。每笔 Solana `SUBMITTING` 预留 64 KiB 记录发送结果，所有占用待处理名额的交易（包括 `SUBMITTING`）另各留 96 KiB 记录终局。其他交易和跨链记录均不能占用这些预留。重启时根据日志恢复预留。预留只针对日志容量，磁盘故障仍会导致写入失败。

首次提交无法为意图和后续记录留足空间时，Router 在调用 `sendTransaction` 前拒绝该笔提交。日志容量或单条记录超限会返回 HTTP 507 和 `RECEIPT_JOURNAL_LIMIT`，不带 `Retry-After`。回执复查也可能遇到该错误，因此仅凭错误码无法判断是否已广播。请保留原签名，联系管理员核查日志容量并通过原签名查询交易，勿盲目重签或重发。

新提交回执的 `feePreflight.signedSimulation` 保存两次模拟的证据摘要、交易与消息摘要、执行环境摘要、金额、费用和计算量。该对象内的 `submitted: false` 描述本地模拟时点，实际提交和结算进度看回执顶层状态。旧日志可能缺少此对象。受控 Bank 或 RPC 账户快照的复算不能证明历史 Bank、主网最终性或生产准入。

### 重启后找回 Solana 交易

配置 `api.transaction_receipt_journal` 后，管理员可通过 `POST /v1/transactions/solana/tracked` 找回本地已登记的提交意图。即使钱包未收到提交响应，也可从首页开始查找。查询不会发送或重发交易。

```json
{"chainKey":"solana:mainnet-beta","limit":10,"activeOnly":true,"refresh":false}
```

服务按当前配置的链标识和创世哈希筛选记录，按签名字符串升序返回。默认只读本地日志，每页 10 笔，最多 50 笔。下一页请求将 `nextAfter` 的非空值传给 `after`，保留其他查询条件。每页独立读取，遍历期间新增的交易可在下一次从首页查询时找回。

默认保留可复查的交易，包括过期后仍可能从历史记录查到的 `EXPIRED`。设置 `"activeOnly":false` 还会列出 `FINALIZED`、`FAILED` 和 `SETTLEMENT_MISMATCH`。设置 `"refresh":true` 时，每页最多 10 笔，逐笔复用 `GET /v1/transactions/{signature}` 的核账逻辑。

Solana 双节点核账时，主节点初判过期后，系统会在同一超时窗口内并行复查两端。两端均须匹配创世哈希，在满足最低上下文槽位的前提下确认 `finalized` 区块高度严格超过 `lastValidBlockHeight`，随后查询历史签名状态和 `finalized` 交易，两项均须明确返回空值。任一端查到签名或交易会返回 `RECEIPT_WITNESS_MISMATCH`，节点滞后、结果缺失或超时会返回 `RECEIPT_WITNESS_UNAVAILABLE`。复查未通过时保留原记录，不自动重发。双端均未查到只代表当时的查询结果，后续仍可刷新并核对迟到的成交记录。

原先通过单节点提交的交易，如果过期时临时增加了见证节点，系统会在本次过期阶段固定复查所用的两个节点。节点高度回退且仍无签名时，保留已有证明和节点绑定。重新观察到签名并记入日志后，本次过期阶段结束，后续复查按原提交策略和当时的节点配置执行。

首次提交时，Router 在把已签名交易交给 RPC 模拟之前复核准备时的创世哈希和所有 finalized 块头。按报价块到采集块的顺序读取，含中间块，逐个核对哈希、父槽、父哈希和时间。每端最多 33 个块头，含创世哈希查询的原始响应总计最多 1 MiB。两端并行，共用报价剩余期限与配置的查询超时（限制在 1 至 15 秒）中较短的一项。准备时或当前配置有多个 RPC 时，除准备主节点外还要求首个通过来源区分检查的见证节点复核，见证端只收到读取请求。缺块、超限或分歧时中止。新回执的 `feePreflight.finalizedBlockReview` 保存两端指纹和准备区块集合摘要 `blocksHash`，单源的 `witnessFingerprint` 为 null。该核对不证明共识最终性或独立故障域。

结算核对沿用提交时记录的主节点和见证节点指纹，调整配置顺序不会交换角色。没有提交复核信息的旧记录仍优先使用准备来源，缺少来源指纹时取首个配置节点。若准备时或当前链配置了多个 RPC 且提交未绑定见证端，则使用首个通过来源区分检查的另一节点核对终局。双方必须返回同一创世哈希、同一槽位的 finalized 状态和相同的签名交易及执行元数据。成功时分别核算实际收付与费用，失败时分别核对错误、费用和余额回滚。第二节点不可用或结果冲突时，刷新会报错并保留原记录。删除备用节点也不能让多源准备的交易降为单源核账。

新双源核账还会从两个节点并行读取该槽位的 finalized `getBlock`，只请求区块和交易首签名列表。每个响应最多 8 MiB，最多接受 65,536 条签名。双方的区块哈希、父块哈希、父槽位和有序签名列表摘要必须一致，目标签名必须恰好出现一次。父槽位可因跳槽而不相邻。缺失区块、非法签名、重复签名或任何分歧都会中止刷新并保留原记录。

从第 4 版日志起，`feePreflight.finalizedBlockReview.accountBlock` 保存账户采集槽和区块哈希。双源核账要求交易收录槽严格晚于该槽。两个节点各按父槽回溯，核对每个中间块的 finalized 块头，直到与提交前已复核的账户块相连。最多核对 160 条父链接，跳过的槽位不计数。每端中间块响应合计最多 1 MiB，两端签名列表及父链查询共用配置查询超时（限制在 1 至 15 秒）。成功和失败回执的 `witness.block.ancestry` 都按槽位升序保留账户块和中间块的槽、哈希、父槽及父哈希，收录块单列在 `witness.block`。缺块、超限、超时或分叉时保留原记录。旧版回执不补造父链证明。

双源核对通过后，`receipt.witness` 提供 `primaryFingerprint`、`witnessFingerprint`、`slot` 和 `observationHash`。新记录的 `witness.block` 还保存 `blockhash`、`previousBlockhash`、`parentSlot`、从零开始的 `signatureIndex`、`signatureCount` 和 `signaturesHash`。日志摘要绑定原始意图、两端来源、区块归属及结算或失败结果。单源终局和旧日志可能没有这份证据。为无见证的旧记录补证时，使用包含终态的刷新请求，两个节点的结果还须与原记录一致。已有见证的终局和 `SETTLEMENT_MISMATCH` 直接读取日志，不会自动改写旧版见证。两端观察一致仍需另验实际故障域独立性和共识最终性。

管理员可用 `GET /v1/transactions/{signature}?verifyBlock=true` 为只有旧版双源见证的 `FINALIZED` 或 `FAILED` 回执补验区块。服务按原指纹分别定位主节点和见证节点，配置顺序改变或插入新节点不改变两端角色。两端须重新核对已签名交易、完整终局和区块归属。原来源缺失、节点分歧或与旧结算不符时保留原记录，可在恢复后重试。已有区块见证时直接返回，无双源见证时拒绝补验。补验不重发交易。带区块见证的公开回执还提供顶层 `legacyObservationHash`，可与同一终局的旧版 `witness.observationHash` 比对。

查看 `items[].receipt` 获取交易状态和结算信息。若该项带有 `error`，返回的是读取本页时的记录，可按签名单独重试。每次刷新消耗仿真配额，整页共享超时预算。并发写入时保留先写入的新记录，迟到的响应无法覆盖它。重复观察到相同结果时不追加日志，`updatedAtMs` 表示上次状态或证据变更时间。

## 查询 BSC Pancake V3 单池回执

管理员向 `POST /v1/transactions/pancake-v3/receipt` 发送 JSON 对象，必填 `transactionHash`，可选布尔字段 `checkBalances`、`checkWitness`、`checkFinality` 和 `persist` 默认关闭。哈希为 `0x` 加 64 位小写十六进制。查询使用当前配置的 BSC 节点，无需保存的报价、签名原文或登记日志。需要配置 `api.pancake_v3_preparation`，且当前副本仍支持对应池和代币。仅处理官方单池 Router 的 type 2 ExactIn 与 ExactOut 调用。

| 状态 | 节点观察结果 |
|---|---|
| `NOT_OBSERVED` | 未查到交易和回执。不能据此断定交易已失败。 |
| `PENDING` | 已核对签名交易，尚未查到打包回执。 |
| `SUCCESS` | 已核对打包交易、事件方向、整数收付及费用。 |
| `REVERTED` | 交易回滚，收付为零，仍记录网络费。 |

`swap` 给出签名交易中的付款人、收款人、池、币种和限额。已打包时，`receipt` 给出区块、耗气量、实际 Gas 单价、网络费及收付。金额按代币最小单位、费用按 wei 返回，均为十进制字符串。服务从节点取得原始交易核验签名，查询过程不签名、不广播。节点须支持 `eth_getRawTransactionByHash` 及所需的历史代码读取。

对打包交易，服务按区块中的位置复算实际耗气量。非首笔会读取前一笔回执，末笔累计耗气必须等于区块总耗气。成功交易要求两条代币转账事件和一条池兑换事件。输入代币可在扣款转账前后附带一条付款人向 Router 授权的 `Approval` 事件。其他事件组合不在此入口的支持范围内。

设置 `checkBalances: true` 时，已打包结果额外返回 `balances`。节点须支持按区块哈希查询历史状态，并能通过 `debug_traceCall` 的 `txIndex` 读取指定交易之前的状态。交易后的读数取自下一笔交易前（`NEXT_TRANSACTION`），末笔则取自块末（`BLOCK_END`）。`transactionIndex` 是被查交易在块内的序号。未观察到或仍在处理中的交易不返回余额。

`before` 和 `after` 中，`native`、`nonce`、`sell` 和 `allowance` 属于付款人，`buy` 属于收款人。池和路由合约的两币余额分别以 `pool` 和 `router` 为前缀。成功时核对付款人扣款、收款人到账、池两侧变化与路由合约无残留增减。`allowanceBehavior` 区分精确扣减、无限授权保留和回滚后不变。回滚仍须扣除交易费并递增 nonce。读取失败或核对不符时，接口不返回余额核对成功结果。

需要交叉核对时，在 Router 的 `api.pancake_receipt_witness_rpc` 配置第二个 BSC 端点。主节点只能有一个。远程端点使用 HTTPS，须通过运营方区分检查。本地测试可用不同端口的两个回环服务。请求只传选项，不接受端点地址。

| 查询选项 | 结果 |
|---|---|
| `checkWitness: true` | 两个节点分别核对同一交易，四种状态均要求结果一致，返回 `witness`，其中 `sources` 为 2，`matched` 为 true。若同时要求余额核对，两个节点都须支持交易追踪。 |
| `checkFinality: true` | 须同时开启 `checkWitness`。仅已打包交易返回 `finality`，包含两个节点较低的 finalized 高度 `blockNumber`（十进制字符串）、该高度的 `blockHash` 和覆盖状态 `status`。 |

检查覆盖时，两个节点须在共同高度给出同一个块，并逐块核对各自的 finalized 标签、共同高度和交易块之间的父哈希链。共同高度达到或超过交易块时返回 `COVERED`，仍落后时返回 `NOT_COVERED`。该检查面向近期交易，所需父链跨度超过 32 块时拒绝核验。查询历史交易可以只开启双节点核对。

结果仅属 `NODE_OBSERVATION`。双节点一致无法证明运营方实际独立，也不能替代共识证明或执行验证。节点不一致、分叉或缺少所需能力时，查询失败，请检查节点后重试。

### 保存和找回 BSC 回执

配置 `api.transaction_receipt_journal` 后，可在回执请求中加入 `"persist":true`。仅保存观察使用版本 18，普通核签登记使用版本 19，附有模拟复查摘要的登记使用版本 20。写入前先升级所有使用该日志的读取器，旧版无法识别新记录。日志由单个 Router 实例独占，与其他链共用 4096 条记录和 16 MiB 文件上限。保存 BSC 观察无需开启交易提交，记录不含签名交易原文。

保存成功时，响应中的 `tracking` 包含交易哈希、状态、三项核对开关、版本号 `revision` 和重组次数 `reorganizations`。未打包时 `blockNumber` 和 `blockHash` 为空。只有执行了覆盖检查的已打包交易才有 `coverage`。版本号从 1 起算，重复观察相同结果不追加日志。

需要保留原报价时，在报价有效期内调用[核签接口](crates/execution-preparation/README.md#verify-an-externally-signed-evm-preparation)，在核签请求中加入 `"persistBinding":true`。新的交易哈希登记为 `REGISTERED`，表示已经核签并保存条款，尚未向节点查询该交易。若已有回执，登记保留已有观察。相同登记可重复提交，同一交易哈希不能改绑其他报价。

登记后的 `tracking.registration` 包含 `quoteId`、`preparationHash`、`planHash`、`bindingHash`、报价时的预计支出 `quotedInput`、预计到账 `quotedOutput` 及签名条款 `swap`。版本 20 还保存 `simulationReviewHash`，供重启后比对当时复查的模拟结果。该摘要不属于钱包签名载荷。预计金额均为代币最小单位。实际支出和到账以成交回执的 `spent`、`received` 为准。交易回滚时两者均为零，网络费单列。仅凭哈希保存的回执没有登记资料。

重启后，管理员可向 `POST /v1/transactions/pancake-v3/tracked` 发送 `{"limit":4}`。该接口只读本地记录，不访问节点。`items` 按交易哈希升序排列，每项与 `tracking` 格式相同。每页默认 4 条，允许 1 到 16 条。若 `nextAfter` 非空，将它作为下一页请求的 `after`。游标必须是当前日志中已有的交易哈希，结果不含该笔交易。翻页期间新增的记录可能排在游标之前，完整核对时请重新从首页开始。

使用找回的交易哈希和三个核对开关重新查询回执。继续保存时可以增加核对项，关闭既有核对项、并发写入冲突、同块结果矛盾或已覆盖的交易发生回退时，服务返回 `RECEIPT_JOURNAL_CONFLICT`。请先重读日志再核对。历史交易超出覆盖窗口时，可省略 `persist` 和 `checkFinality` 单独复查，这不会改变已保存的记录。

从仓库根目录运行[本地签名与打包专项](crates/execution-preparation/README.md#signed-pancake-v3-execution-in-a-local-vm)后，可在同一终端运行 `node frontend/test/pancake-receipt-browser.mjs`。浏览器测试需要 Playwright 和 Chrome，使用 `XONE_PANCAKE_PREP_DIR` 中的 `pancake-receipts.json`、`pancake-balances.json`、`pancake-witness.json`、`pancake-tracked.json` 和 `pancake-registered.json`。成交、回滚与余额来自隔离虚拟机，交易追踪接口、处理中、未观察到及双节点链头由本地服务模拟。

## 范围与证据

完整功能与未完成条件记录于上层 DEVELOPMENT_PROGRESS.md（唯一项目进度记录）。HTTP日志、重启和合成数据只能证明本地实现，不能替代Kafka事务、PG租约、真实链/协议数学、独立执行、多区HA及容量验收。

## 已接通的Kafka开发通道

配置完整的`control`与`journal.kafka`字段后，可选择`journal.transport=kafka`。两个解析器使用PG租约和Kafka stable transactional.id；本地prepared不可见，Kafka COMMIT成功后原子保存state/seq/cursor。路由器取owner `/internal/chains/{chain}/bootstrap` 的同批snapshot/cursor，使用独立replica identity读取完整固定分区，禁自动offset提交。超出有界尾窗时重新恢复当前checkpoint。

同一链和游标的重复提交必须匹配区块引用、池状态、提交类型及规范化事实。副本暂停并从原游标恢复后保留已核对的摘要。冷启动检查点不携带原始事实，副本只在首次收到与当前有效视图一致且通过校验的提交时绑定摘要。随后出现冲突会撤销视图，重新加载相同游标不能解除冲突。

开发配置使用显式明文连接，生产模板启用 Kafka mTLS。真实 ISR、多区故障和发布验收记录见上层进度文档。`VERIFIED` 仍需独立执行后端。

## 代币行为和 ExactOut 状态限制

`GET /v1/quote-options` 的每个池都有 `tokenBehaviorCapability`。它描述快照中的池级声明，实际可用性还取决于 `available`、交易方向和协议检查。只有 `standard` 标为 `allowed`。转账税和重定基准等声明标为 `simulation-only`，暂停或黑名单标为 `blocked`，无法识别的声明标为 `unknown`。后三类均不进入普通报价，成功报价及无地址估算在 `quality.tokenBehaviorRestrictions` 按池列出限制。仅限仿真表示需要真实交易上下文和余额差验证，不授予仿真或执行资格。

已识别的 V2 池若只能估算 ExactOut，`estimateOnlyExactOutReason` 可指明缺完整交换状态（`MISSING_V2_SWAP_STATE`）或缺实测余额（`MISSING_RAW_BALANCES`）。带地址请求没有候选、所有目标入边均为同一原因受限的直连池且搜索未截断时，HTTP 404 的 `NO_ROUTE` 响应附加对应 `reason`。多种原因并存时不作单一归因。无地址估算不能用于执行。

ExactIn 和 ExactOut 无法成交时，若搜索未截断且完整路径的整单探测均缺少 tick 数据，HTTP 404 返回 `{"error":"NO_ROUTE","reason":"INSUFFICIENT_TICK_DATA"}`。可用的备选路线和拆单仍参与计算。预算耗尽、普通容量不足或同时出现不同失败原因时，不据此推断 tick 数据不足。

## 报价视图预算

启动时从路由配置的 `api.quote_view_budget` 加载预算。升级旧版手写配置时，需在 `api` 下加入以下字段。四项均为正整数，单链上限不得超过对应总量。解析服务配置不能带该字段。

```json
"quote_view_budget": {
  "per_chain_views": 32,
  "total_views": 128,
  "per_chain_bytes": 536870912,
  "total_bytes": 2147483648
}
```

随附配置允许每条链的报价请求及缓存同时持有 32 个版本、估算 512 MiB，单个 `Replica` 的所有链合计 128 个版本、估算 2 GiB。报价读取使用 `quote_view`。状态发布、恢复与管理读取不受报价名额限制，因此链就绪时新版本的报价仍可能被限流。

除单链和全局上限外，每条已配置的链都有保底额度：版本数为全局总数除以链数的两倍（至少 1），字节数为全局总字节除以链数的两倍，且不超过单链上限。链可以借用其他链保底之外的余量，不能占用别链尚未使用的保底。全局版本数少于链数时不设版本保底。

同一发布版本的并发读者共用名额。池内容与顺序完全一致时复用池集合。局部更新或重排时按池 ID 匹配，只共享内容完全一致的池，写入克隆的池会先分离其数据。正反向邻接、池拓扑和来源索引使用持久化有序树，局部修改只复制涉及的树路径。池顺序决定候选遍历顺序，重排后按新顺序计算排名。每次发布仍校验完整池集合。

外部 `Record` 走 `Replica::apply`，必须核验调用方提供的完整池摘要。Kafka 在线消费与远端检查点尾段回放在组装器校验帧、载荷校验和、身份及快照后，将已解码的日志单元交给 `Replica::apply_journal`。该单元没有独立的池摘要，副本直接从有序池数组计算一次。两个入口共享事实、范围、代次、重组和发布校验。

Kafka 冷恢复时，若检查点游标暂时高于 `read_committed` 水位，已绑定物理主题的读取器可在原截止时间内按 5、15、30、50 毫秒的间隔复查。每次复查先验证主题身份。水位回退、游标已被裁剪或尾段超预算时拒绝恢复。只有在对应游标读到原始提交并核对全部快照内容后，才能使用等待所得的结果。已应用游标续读、重组恢复和无法确认主题身份的旧版开发环境不会触发该等待。

计算载荷与协议摘要时，每个池只生成一次规范 JSON。按协议和适配器分组后，按池 ID 的顺序复用规范字节。只有分组覆盖全部池且顺序完全一致时才复用完整摘要。编码缓冲区在分组结束后释放，旧视图不持有它。

池载荷、池集合和图在链内分别去重计费。首次准入新池集合时扫描其载荷。不同版本的图共用同一份池顺序、池拓扑、来源集合或正反向邻接列表时，这份分配只计一次。内容相同但独立分配的列表分别计费。每张图单独计入索引键值、排除原因和分项估算数组，共享树节点上的键值仍可能重复计费。

后续准入和指标采集清理已释放的版本，按引用扣减，不重扫所有活跃版本的池。最后一个版本释放后，下一次清理会移除该链的计费表。估算未包含计费哈希表、树节点空闲空间及分配器等开销，不能用作进程 RSS 上限。

每条链独立串行写入。构图期间，同一规范链和准入范围内的旧视图可以继续报价，新视图完成后一次切换。权威基线切换规范链或范围时会撤销旧视图，发现无可报价边时也会撤销。若此时构建失败，副本在内存中保留恢复基线的引用和池内容摘要，拒绝回退及同序号内容冲突，直到合格的新视图发布。

超限时 API 清理已过期或已撤销的缓存，有回收才重试一次。仍超限返回 HTTP 503 和 `QUOTE_VIEW_BUDGET_EXHAUSTED`。按链观察 `xone_quote_view_versions`、`xone_quote_view_estimated_bytes` 和 `xone_quote_view_rejected_total`。最后一项统计副本拒绝次数，包含清理后重试成功的首次拒绝。可用 `Replica::quote_view_stats` 同时查看单链和全链用量。

在 `dex-router` 目录运行双副本规模测试。两个副本按相同顺序更新，每个区块只改变一个池的余额。测试检查旧视图占用、超限拒绝、释放恢复和重组后的旧视图失效。

```bash
XONE_PRESSURE_POOLS=4096 XONE_PRESSURE_BLOCKS=20 \
  cargo +1.90.0 test --locked --release -p xone-state-replica \
  --test large_graph_pressure scaled_dual_replica_publication -- --ignored --exact --nocapture
```

输出的微秒分位只统计 `Replica::apply`，不含构造记录和报价搜索。测量进程峰值时可先用 `--no-run` 构建，在 macOS 上用 `/usr/bin/time -l` 直接运行测试二进制并保留上述过滤参数，避免把编译器内存计入结果。

将上面的测试名换成 `scaled_journal_publication`，可比较已解码日志单元到发布完成的耗时。每个区块向两个副本提供相同数据，交替执行先后。旧路径 `explicit_record_us` 包含显式构造池摘要和调用 `apply`，新路径 `apply_journal_us` 直接调用日志入口。每轮还会核对完整池内容、图版本、视图标识、协议摘要和报价。计时不含 Kafka 拉取、解码及报价核对。

## 环境配置与调试

`routing.max_pools_per_hop` 与 `routing.max_touched_ticks` 可分别设置每次路径扩展的不同物理池上限和单笔报价累计遍历步数上限，取值为正整数。省略字段时，对应上限不启用。候选搜索最多使用剩余遍历步数的一半，其余供拆单分配及重算使用。遍历计数包括 tick、bin、bitmap 扫描和失败探测。

启用每跳池数上限时，ExactIn 和 ExactOut 在占用名额前先检查剩余跳数内能否到达目标，排除已使用的池、已访问的代币和禁用池。搜索策略 `quote-search-policy/201` 为每次搜索的多跳检查单独分配最多 `max_expansions` 次边检查。额度耗尽时保留尚未判明的候选，最后一跳仍按索引检查。可达的路径还须通过金额试算。

从 `quote-search-policy/202` 起，每跳允许至少两个池时，即使直达池已占满名额，搜索也会在原预算内尝试一条续路。按完整路径的收付金额比较，保留最佳全额直达，其余名额优先考虑更好的全额路径，再比分片汇率。若没有全额路径，保留一个可完成续路的池参与拆单。每跳只允许一个池时仍优先全额直达。

从 `quote-search-policy/203` 起，两个互不冲突的池或路径参与拆单且候选数即将超限时，搜索在已有试算后，按可行分配区间从两端向内取八分之一、十六分之一的整数偏移量。这给只适合承接小额的池参与分配的机会。新增试算与原搜索共用预算，仍按实际金额选择已验证的分配。

从 `quote-search-policy/208` 起，候选裁剪前还会试算配置网格的首个和末个拆分点。ExactIn 按卖出总量分配，ExactOut 按目标买入总量分配。按执行顺序对累计数量向下取整，剩余原子单位交给后一路。以 100,001 分 20 份为例，第一路可取 5,000，最后一路可取 5,001。只比较符合容量及顺序限制的方案，同一路径同一数量复用试算结果。该步骤沿用原搜索预算。

`GET /v1/quote-options` 报告配置上限。成功响应的 `quality.candidateSearch` 分别标记每跳池数截断和候选遍历截断，`quality.traversalBudget` 报告累计消耗。搜索截断后仍无法完成分配时，接口会返回预算错误。

`config` 只有 `config-dev.yaml`、`config-test.yaml`、`config-prod.yaml` 三个完整配置文件，不使用 manifest、配置版本、文件清单或文件摘要。`make run CONFIG=config/config-test.yaml` 可选择环境；`--check-config` 只校验所选文件，不连接数据源。

开发配置通过本机 8091、8092 端口的解析器消费 evm:1 与 solana:mainnet-beta 快照。两个解析器各自连接主网公开 RPC。测试配置供本地回归使用。生产模板需要填写上游解析器、Kafka 及认证参数，并挂载只读消费者证书。 [生产连接配置](../README.md#kafka--postgresql-集成)

配置结构、重复键、字段取值检查仍保留。运行中使用的配置/报价上下文指纹为派生业务数据，不是配置包 SHA256 校验；公开指纹不包含 API token。

路由器访问受保护的解析器时，在 `journal.source_auth_tokens` 中按 owner HTTP 基地址配置上游 token；它与路由器自身的 `api.auth_token` 独立。未配置的上游请求不发送 Authorization。集成工具会显式填入本次临时凭据。

正式服务入口为 `cmd/dex-router/main.rs`；测试资源统一在 `test/` 下，按 `contracts`、`fixtures`、`cmd` 分类（仅有调试程序的服务包含 `test/cmd`）。


## 前端能力与只读执行准备

`GET /v1/quote-options`返回当前可报价图、池、交易方向、ExactIn/ExactOut能力及不可用原因。`POST /v1/quotes/{id}/prepare`为限定Meteora单池模板检查已有执行账户并生成待签名Solana交易；RPC仅取本服务配置，不接受请求指定节点。该入口不签名、不广播，缺失账户返回blockers，仍需独立模拟。

Solana 交易准备返回 `ready=true` 前，从采集执行账户的同一 RPC 核对 finalized 区块，并将 `finalizedBlocks` 纳入 `preparationHash`。同槽只读一次（`SAME_SLOT`）。账户采集槽较新时，按 `parentSlot` 逐块回溯到报价槽，核对每条链接的父哈希。直接父子关系仍为 `DIRECT_PARENT`。跨多个区块时，`relationship` 为 `VERIFIED_ANCESTRY`，`intermediates` 按槽位升序列出两个端点之间的完整块头。跳槽不额外计数，区块时间不决定父子关系。

从账户采集块到报价块最多核对 32 条父链接。超过上限返回 `409 PREPARATION_ANCESTRY_LIMIT`，请重新报价。跨过报价槽、重复区块哈希或链接不符均返回 `409 PREPARATION_BLOCK_CONFLICT`。来源暂缺块时可在原期限和字节额度内从备用节点重新采集整笔准备所需的数据。该校验只核对同一节点返回的区块链路，独立历史 Bank 验证由原生证据流程提供。

报价来自 Yellowstone 原生 Bank 时，Solana 独立仿真核对对应适配器的报价账户版本，包括池、vault、mint、池配置及适用的 tick 或 bin 账户。费用结果中的 `quoteBankCoverage` 绑定 owner 证明摘要，同时报告必需、已核对和采集的账户数量。程序和交易账户以各自实际证据接受核对，手续费仍由独立执行或链上回执提供。

配置 `simulation.solana_candidate_cost_max_plans` 可在正常 ExactIn 和 ExactOut 中启用 Solana 候选的网络费评分。该选项需要支持 RPC 捕获的 SBF 运行时、可读取原生 Bank 证明的 Parser 和链 RPC。账户读取、recent blockhash 与费用读取须匹配报价的 finalized Bank，SBF 须复算相同成交量和消息网络费。ExactIn 的输出币或 ExactOut 的输入币为 SOL 或经典 SPL WSOL 时，网络费按同单位计算，留存租金单列。只有完成比较的全部候选费用齐备时，`costs.rankingObjective` 才用于选路。其他场景采用同批候选的毛额目标。

可以另配 `simulation.solana_native_valuation` 的 `observations_file` 和 `policies`，用配置的 Ed25519 签名人法定人数核验其他 SPL 币种的价格。每条策略指定 Solana 链、创世哈希、mint、公钥、阈值和时效。价格簿复用 `PriceBook` 签名格式，以原子单位表示 `token_atoms / native_atoms`，必须绑定到当前待报价的 finalized slot、块哈希、父哈希和区块时间。报价在有效窗口内固定该簿，先复算 lamports 网络费，再按有界整数比例向上取整。响应披露原费用、所选价格簿摘要和用于排序的币种费用。找不到合格价格时整批按毛额排序。价格发布方应原子替换配置指定的观察文件。

对于 FAST 报价，如果已有候选成功计价，随后 SBF 仿真名额用尽，系统会停止继续计价，在已计价候选中按净额选案。此时 `quality.costRanking` 的 `simulationBusyCutoff`、`simulationBudgetExhausted` 和 `simulationRetryable` 均为真，`quality.budgetReasons` 包含 `SBF_SIMULATION_BUSY` 和 `PRICING_INTERRUPTED`。单次仿真超时会另外列出 `SIMULATION_ATTEMPT_DEADLINE`。重发相同请求会重新评估候选。首笔即繁忙或已有候选缺价时，仍按毛额比较。VERIFIED 报价继续要求独立执行证据。

在有版本证明的 Bank 上计算 Solana 候选费用时，若 SBF 至少有两个空闲名额，且候选剩余预算不超过运行时超时，Router 可在读取账户前启动一个独立进程加载 Python 运行库。此时保留一个名额给其他仿真。只有准备结果、账户快照和 Bank 证明均通过校验，才向该进程发送本次输入。进程只服务一个候选，取消时终止并回收。并发上限为 1 或没有多余容量时，仍在取证后启动。

#### Solana 多跳与拆单的费用复核

多跳和拆单都在一笔签名交易内执行。对使用调用方中间代币账户的路线，签名前的独立执行和提交前的 RPC 模拟都要核对准备时的起始余额及模拟后的余额。实际结算按该笔交易的执行前后差额核账。回执的 `settlement.intermediateAccounts` 按账户列出地址、代币 mint、代币余额净增加量 `creditedTokenAmount` 和新增租金 `rentDepositNative`。这些增量与收款人的最终到账分列。已有余额不计入兑换所得，新增租金也不重复计入网络费。

使用已配置的本地 SBF 环境，在 `dex-router` 目录运行以下专项。两个本地虚拟机从同一份受控账户数据出发，分别执行同一笔签名交易。只有主节点接收一次提交。测试覆盖双跳和拆单各自的 ExactIn 与 ExactOut、重启恢复和重复提交。第二个池由测试构造，两节点不代表独立主网见证。

```sh
RUST_MIN_STACK=16777216 cargo test --locked -p xone-quote-api --test solana_native_economics \
  -- solana_route_economics::submission:: --test-threads=2
```

启用同一 Bank 的网络费评分后，可通过 `simulation.solana_compute_unit_price_micro_lamports` 配置每个计算单元的价格，单位为微 lamport。默认值 0 保留原消息。非零时，单池和多腿交换使用同一单价，在消息开头依次设置计算单元上限和单价。纯 Raydium CPMM 按每腿 200,000 CU 计算，最高 1,400,000 CU。包含 Raydium CLMM 或 Orca 的路线使用 1,400,000 CU。启用前请检查部署涉及的协议，其他交换适配器尚不支持这一选项。

优先费按 `ceil(计算单元上限 × 单价 / 1,000,000)` 计入消息费用。准备结果中的 `feeLamports` 已包含 `priorityFeeLamports`，计算净额时只扣一次。举例来说，单价 11 微 lamport 时，200,000 CU 的优先费为 3 lamports，400,000 CU 的优先费为 5 lamports。保留在代币账户中的租金不参与这一计算。

在 `quality.costRanking` 中，`candidateExecutions` 按计划哈希保存已执行候选。一次交易中的多条路径共用一笔消息网络费。ExactIn 按实际到账减去折算费用取最大值，ExactOut 按实际支出加上折算费用取最小值。中间账户留存租金单列。只有 `costAdjustmentApplied` 为真时才能将排序解释为已计入网络费，范围限于本次搜索中参与比较的候选。

拆单按净额胜出且同批有已成功计价的单路径时，`quality.costRanking.solanaSingleRouteComparison` 给出最佳单路径与所选拆单的费用后金额。单路径可以包含多跳。单路径净额相同时取计划哈希字典序最小的一条。ExactIn 的 `improvementAtoms` 等于拆单净到账减去单路径净到账，ExactOut 则等于单路径含费支出减去拆单含费支出。金额均以 `token` 的最小单位表示。两份计划及执行证据的哈希随对照结果绑定到 `quoteId`。预算截断时，未评估的候选不参与比较。

复核选案时，将 `selectedExecution` 中的 `routeLegs` 依次对应到报价路径，`routePathEnds` 记录各条路径结束处的累计跳数。例如第一条路径两跳、第二条路径一跳时，边界为 `[2, 3]`。总收付相同仍需逐跳核对金额，且中间余额须已核平。Orca 原生两跳还需核对中间代币转账费、金库扣款和实际到账。

在已配置 `test/contracts/sbf-runtime/rpc-capture.json` 及本地运行时的环境中，从 `dex-router` 目录执行下列命令。SBF worker 嵌入 Rust 构建，改动后须通过 Cargo 重新构建测试目标。

```sh
RUST_MIN_STACK=16777216 cargo test --locked -p xone-quote-api --test solana_native_economics \
  -- solana_route_economics --test-threads=1
```

测试用受控双池执行原 Raydium CPMM 与 SPL Token 程序。两跳用例核对中间账户的原有余额、`VERIFIED` 报价和 `/prepare` 的交易摘要。拆单用例先以 5,000 lamports 基础网络费测量毛额优势，再将额外优先费设在该差值上下各 1 lamport，核对 ExactIn、ExactOut 的最终净额及选案。报价所用的原程序在本地运行。未连接主网发送交易。

设置 `XONE_SOLANA_COMPARISON_DIR` 可导出双池测试的请求和报价。每个文件包含 `request` 和 `quote` 两个字段。两种模式各有三份结果，`split` 为拆单胜出 1 个原子单位，`single` 为单路径胜出，`fallback` 为单路径费用所在的 slot 超前、整批回退到毛额排序。只有 `split` 包含单路径对照。

在 Unix 上，以上命令还会运行 `solana_route_economics::busy`。测试用临时运行时清单将 SBF 并发设为 1，在第四次 Bank 见证返回前让第二个请求占用名额。检查首个请求保留三份已执行的计价结果，再释放名额并用原请求复验四份结果。附加 `--nocapture` 可查看两种模式的毛额、费用和目标值。

前端目录位于根目录`frontend/`。`api.cors_allowed_origins`允许明确的HTTP(S) origin；缺省只允许本机5173端口。完整限制和测试方式见`../frontend/README.md`。

`/prepare`现在接受`createDestinationAta`和`simulate`可选布尔字段。前者只为缺失的规范经典SPL收款ATA加入幂等创建指令，后者执行只读RPC模拟并核对实际收付；租金和网络费分开计入payer资金要求。模拟成功为`RPC_SIMULATED`，不扩大VERIFIED或公开build准入；仍不签名或广播。

`/prepare`新增可选`wrapSourceSol`，仅对Meteora输入WSOL模板生效：按最大输入与现有WSOL余额差额准备System transfer/SyncNative，必要时创建规范输入ATA。租金/fee/包装金额分别报告并校验总SOL支出；余额仍保留为WSOL，不隐式关闭或退款。QuoteRequest仍使用WSOL，不向报价图中加入隐式SOL边。

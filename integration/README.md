# 本地集成测试

`integration` 管理跨服务构建、代码一致性检查、公共测试数据、本地基础设施联调和测试报告。

参考依赖的下载内容、第三方构建产物和执行证据保存在本地，不随当前 Git 提交分发；版本清单、验证代码、许可证和准备说明继续保留。首次克隆后运行参考测试前，请先按 [参考缓存说明](tools/reference/README.md) 准备对应依赖及测试数据。

- `compose/`：本地服务组合与生成的配置 bundle，使用各服务自己的 Dockerfile。
- `postgres/schema.sql`：控制面数据库初始化源。
- `runbooks/`：本地故障排查与操作手册。
- `Makefile`：编排三个服务的构建和测试，构建命令全部调用服务自己的 Makefile。
- `tools/ci/`：协议/golden/样本副本、服务职责边界、联调日志检查，以及凭据和 Compose 配置准备。
- `tools/acceptance/`：离线三进程测试、PG/Kafka 集成、双副本与旧主隔离测试、报告生成。
- `test/`：公共 golden 和合成样本维护源；服务保留独立单测及开发模式所需副本。
- `schemas/log-event.schema.json`：集成测试日志字段规范。
- `artifacts/local/`：本地报告和日志，不进入版本控制。
- `.runtime/`：测试基础设施数据和依赖缓存，不进入版本控制。

## Router 独立测试数据

在仓库根目录执行 `make -C integration router-evm-fixtures`，将固定部署归档、Avalanche 状态证明和 Uniswap V2 原件复制到 Router 本地测试目录。首次缺少原件时从 npm 下载并核验锁定摘要。已有缓存可离线复用，内容冲突时停止。

`make -C integration unit` 和 `make -C integration check` 先执行 `router-evm-runtime`。它准备上述副本并检查 Router 本地 Node 依赖。首次安装在临时目录运行锁定的 `npm ci --prefer-offline`，优先复用 npm 缓存。已有依赖与清单冲突时停止并保留原文件。参见 [Router 独立测试说明](../dex-router/README.md#独立复现有序拆单)。

`make -C integration contract-test` 会先准备这些副本。直接执行 `python3 integration/tools/ci/contracts.py` 只检查副本，不生成或修复数据。

## 固定快照报价回放

从仓库根目录运行。将 `XONE_GRID_REPORTS` 设为固定 EVM 回放输出目录的绝对路径，包含 14 个样本子目录和各自的 `report.json`。将 `XONE_LOCAL_BANK_REPORTS` 设为本地三协议 Bank 归档目录的绝对路径，包含 `restarted-snapshot.json` 和 `restarted-quotes.json`。两组输入可分别运行。测试拒绝覆盖已有输出，调试构建使用 16 MiB 线程栈。

```sh
export RUST_MIN_STACK=16777216
out=$(mktemp -d "$PWD/integration/artifacts/local/quote-grid.XXXXXX")
(
  cd dex-router || exit 1
  XONE_GRID_OUTPUT="$out/evm.json" cargo test --locked -p xone-quote-api --test launch_grid fixed_evm_grid -- --ignored &&
  XONE_GRID_OUTPUT="$out/bank.json" cargo test --locked -p xone-quote-api --test launch_grid local_bank_grid -- --ignored
) && python3.11 integration/tools/acceptance/quote_window_coverage.py --require-same-snapshot-coverage "$out/evm.json" "$out/bank.json" > "$out/matrix.json"
```

在 `same_snapshot_matrix` 中，每个链与协议组合要求同一快照、池、协议版本及代币对的双向 ExactIn 和 ExactOut 单池报价。严格模式缺格时仍输出明细并返回非零。上述本地 Bank 不计入 Solana 主网，单用这两份报告预期仍缺主网 12 格。现场启动器 `launch_quote_windows.py` 也支持同名开关。金额对照需另看每条回放的 `reference_kind`。只有 `ARCHIVED_VM_FORWARD_OUTPUT` 对照归档原合约正向结果，`LOCALNET_PREVIOUS_ROUTER` 仅对照同 Bank 的旧 Router，`ROUTER_ONLY` 没有独立金额证明。

### EVM 原合约金额对照

生成上述 `evm.json` 后可单独执行。使用 Python 3.11、Node 22 和 `integration/.runtime/stable-reference/node_modules` 中的 ethers 5.8.0、Ganache 7.9.2、solc 0.8.19，依赖锁见 `integration/tools/reference/stable-models`。保留固定回放的原始目录名和仓库内归档。

```sh
tools=integration/tools/acceptance
python3.11 "$tools/grid_parity.py" "$out/evm.json" "$XONE_GRID_REPORTS" "$out/parity.json" --run
```

`--run` 在本地并行执行三个引擎，结果和日志写入新目录 `parity.json.evidence/`。重复运行需换输出名。将 `--run` 换为已有的 `v2.json v3.json lfj.json` 三个文件路径仅比较文件，不能取得本次执行凭证。汇总按原子单位分别核对输入、输出，要求 14 个池各有四条记录。Ethereum 两个 Uniswap V2 池分别验收，按链和协议族去重后合计 52 格。

V2 用池合约检查报价与相邻一个原子单位的成交边界。V3 用池合约执行带符号的交换量，核对回调与余额。两者使用本地标准代币模型。LFJ 只调用池的 `getSwapIn` 和 `getSwapOut`。结果仅适用于固定历史输入，不证明真实代币转账、当前流动性或主网交易执行。

### Solana 本地 Bank 原协议金额对照

使用上面生成的 `bank.json` 和同一槽 296 的快照。在仓库根目录用已缓存的依赖离线构建三个参考程序。需要 Rust 1.90.0 和 Python 3.11。

```sh
python3.11 integration/tools/ci/solana-advanced-build.py &&
CARGO_TARGET_DIR="$PWD/integration/.runtime/raydium-reference/target" \
  rustup run 1.90.0 cargo build --locked --offline \
  --manifest-path integration/tools/reference/raydium-cpmm/Cargo.toml &&
python3.11 integration/tools/acceptance/bank_grid_parity.py "$out/bank.json" \
  "$XONE_LOCAL_BANK_REPORTS/restarted-snapshot.json" "$out/native.json" &&
python3.11 integration/tools/acceptance/bank_grid_test.py "$out/bank.json" \
  "$XONE_LOCAL_BANK_REPORTS/restarted-snapshot.json"
```

固定请求、快照和视图通过摘要绑定。ExactIn 从输入逐跳向后计算，ExactOut 从目标输出逐跳反推。报告保存参考程序和调用输入、结果的摘要，核对 12 个单池格与 4 条双跳路径的各段金额和模拟金库增减。检查 `matched_cells` 为 12，按 `single_pool_cells` 查看每个池、方向、模式的金额和差值。`mixed_route_indices` 单列双跳路径，不用其中的单跳补格。覆盖 Raydium CPMM、Raydium CLMM 和 Orca Whirlpools。仅验证本地原生数学，未执行 SBF、CPI 或代币程序，不计入主网 64 格。

### Agave 新采集的逐请求金额对照与重启回放

运行 `live_validator::native_validator_publishes_three_protocol_quotes` 后，将 `XONE_LOCAL_BANK_REPORTS` 设为该次输出目录的绝对路径。需要上节的三个原生数学程序。先保留采集时 `restarted-snapshot.json` 和 `restarted-quotes.json` 的原始字节 SHA-256，分别导出为 `XONE_LOCAL_BANK_SNAPSHOT_SHA256` 和 `XONE_LOCAL_BANK_QUOTES_SHA256`。复验沿用这两个值。下列命令从仓库根目录运行。

```sh
export RUST_MIN_STACK=16777216
out=$(mktemp -d "$PWD/integration/artifacts/local/agave-grid.XXXXXX")
python3.11 -B integration/tools/acceptance/live_bank_quote_parity.py "$XONE_LOCAL_BANK_REPORTS" "$out/native.json" &&
(
  cd dex-router || exit 1
  for test in captured_bank_grid captured_bank_plan_grid
  do
    XONE_GRID_OUTPUT="$out/$test.json" cargo test --locked -p xone-quote-api --test launch_grid -- --exact "$test" --ignored || exit 1
  done
)
```

逐请求核验读取 `initial`、`replayed`、`withdrawn`、`restarted` 四组报价。每组有三个池的 12 种单池请求和 CPMM 与 Orca 间的 4 种双跳请求。成功响应按各自的解析记录复算，停机时检查撤权。独立的重启回放把同一批请求放在一份重启快照上重算，原报价可能出自更晚的槽，只有引用完全相同才与旧 Router 对照。新入口不补造缺失请求，原固定槽 296 入口保持独立。两种本地验证均不证明主网覆盖或实际成交。

对上述两个回放文件做同一 Bank 的金额和计划复验时，使用采集阶段保留的两个原始摘要。复验从归档请求各自的解析快照和指定的重启快照分别计算原生金额，核对同版本的估算与带地址计划，逐跳校验双跳路径及结算。输出文件须为新路径。

```sh
python3.11 -B integration/tools/acceptance/captured_bank_parity.py \
  --directory "$XONE_LOCAL_BANK_REPORTS" \
  --snapshot-sha256 "$XONE_LOCAL_BANK_SNAPSHOT_SHA256" \
  --quotes-sha256 "$XONE_LOCAL_BANK_QUOTES_SHA256" \
  --estimates "$out/captured_bank_grid.json" \
  --plans "$out/captured_bank_plan_grid.json" \
  --output "$out/captured-check.json"

XONE_CAPTURED_BANK_REPORTS="$XONE_LOCAL_BANK_REPORTS" XONE_CAPTURED_BANK_GRID_DIR="$out" \
  python3.11 -B -m unittest discover -s integration/tools/acceptance/tests -p test_captured_bank_parity.py
```

新回放测试通过单独的环境变量选择输入。运行整组测试时，`XONE_GRID_CASE_DIR` 和 `XONE_LOCAL_BANK_REPORTS` 同时设置仍会启用原固定槽 296 的计划检查。

### Solana 原生 Bank 与 Router 联合空盘恢复

使用上节三协议采集目录作为模板，只取归一化校验过的初始账户和配置。按[本机验证器说明](../chain-parser-rust/crates/bank-source/README.md)准备配套的 Agave 和 Yellowstone，设置 `XONE_LIVE_YELLOWSTONE_VALIDATOR` 和 `XONE_LIVE_YELLOWSTONE_PLUGIN`。需要 Python 3.11、protoc、上述三个原生数学程序，以及可供 `infrastructure.py` 创建独立 PostgreSQL 和 Kafka 的环境。命令从仓库根目录运行。

```sh
(
  set -e
  out=$(mktemp -d "$PWD/integration/artifacts/local/native-cold.XXXXXX")
  (cd chain-parser-go && go build -trimpath -o "$out/source-evidence" ./cmd/source-evidence)
  (cd chain-parser-rust && cargo build --release --locked --bin chain-parser-rust --bin source-evidence-rust)
  (cd dex-router && cargo build --release --locked -p dex-router --bin dex-router)
  python3.11 -B integration/tools/acceptance/native_cold_recovery.py \
    --parser chain-parser-rust/target/release/chain-parser-rust \
    --router dex-router/target/release/dex-router --auditor "$out/source-evidence" \
    --bank-auditor chain-parser-rust/target/release/source-evidence-rust \
    --template "$XONE_LOCAL_BANK_REPORTS" --validator "$XONE_LIVE_YELLOWSTONE_VALIDATOR" \
    --plugin "$XONE_LIVE_YELLOWSTONE_PLUGIN" --output "$out/recovery"
)
```

测试创建新账本，停止原解析器和 Router，等租约过期后仅裁剪测试创建的 Topic。空盘 Router 先检查无源时拒绝报价，再启动空盘解析器，检查接管后的相邻 Bank、私有副本回执、历史缺口和报价金额。每个 Bank 复算 12 个单池请求和 4 个双跳请求。对照使用本地节点的 finalized RPC 与独立协议数学，不能用作主网独立见证或实际结算证明。

需要统计机器负载下的报价结果时，可额外设置 `XONE_LIVE_YELLOWSTONE_MEASURE=1`，并用 `XONE_LIVE_YELLOWSTONE_MEASURE_COUNT` 调整稳定阶段的成对组数（默认 200，可调小或调大）。每次主服务和对照服务请求都会追加到各自输出目录的 `measure.jsonl`，测试结束打印状态和错误码数量、成功率以及 p50、p95、p99 延迟。测量模式只放行 `504 BUDGET_EXHAUSTED` 和 `503 STATE_TOO_OLD`，固定流程超时为 180 秒，scope handoff 外层超时为 300 秒；默认模式分别为 30 秒和 120 秒，其他断言保持不变。

### 报价链头与中间分叉

从仓库根目录指定已构建的 Go 解析器和 Router，运行两个本地进程。测试使用 HTTP 开发日志和合成 EVM 区块，无需 Kafka 或主网连接。

```sh
XONE_HEAD_PARSER="$out/chain-parser-go" XONE_HEAD_ROUTER="$out/dex-router" \
  python3.11 -B -m unittest discover -s integration/tools/acceptance/tests -p test_quote_head_process.py -v
```

已确认块为 100，最新块为 102，允许落后两块。先核对双向 ExactIn 和 ExactOut 估算及双向带地址 ExactIn 报价，重复请求检查报价 ID。仅修改 101 的父哈希后，解析器的 `quote-head` 及六个请求都必须返回 503。恢复父链后再核对同一快照上的金额和链头。此样本没有带地址 ExactOut 所需的实测余额与交换状态。

### 同一候选版本的空盘恢复联验

沿用上节的 Agave、Yellowstone、初始账户模板和原生数学程序。另需本机 Kafka 4.2、兼容的 JDK，以及 Docker 中的 `apache/kafka:3.9.1`。运行前将 `XONE_AUTHORITY_KAFKA_HOME` 和 `XONE_AUTHORITY_KAFKA_JAVA_HOME` 分别指向 Kafka 和 JDK 安装目录。从同一个干净检出目录构建一次，三次演练共用 Router 和 Go 检查程序。

```sh
(
  set -eu
  out=$(mktemp -d "$PWD/integration/artifacts/local/candidate-cold.XXXXXX")
  (cd chain-parser-go && go build -trimpath -o "$out/" ./cmd/chain-parser ./cmd/source-evidence)
  mv "$out/chain-parser" "$out/chain-parser-go"
  (cd chain-parser-rust && cargo build --release --locked --bin chain-parser-rust --bin source-evidence-rust)
  (cd dex-router && cargo build --release --locked -p dex-router --bin dex-router)
  cp chain-parser-rust/target/release/chain-parser-rust chain-parser-rust/target/release/source-evidence-rust \
    dex-router/target/release/dex-router "$out/"
  python3.11 -B integration/tools/acceptance/candidate_cold_recovery.py \
    --bin-dir "$out" --template "$XONE_LOCAL_BANK_REPORTS" \
    --validator "$XONE_LIVE_YELLOWSTONE_VALIDATOR" --plugin "$XONE_LIVE_YELLOWSTONE_PLUGIN" \
    --output "$out/joint"
)
```

两次 Go 演练使用[本地 EVM 测试链和合成储备](#kafka-日志裁剪后的接管)，Rust 演练使用新建的本地 Agave 账本。各次演练都在独立环境中裁剪自己的测试日志。通过仅证明这组程序在受控环境中能恢复并继续报价。主网窗口、独立见证和跨故障域恢复仍需现场验收。

### Solana 报价与账户采集区块核对

使用本地执行 Bank 的受控 RPC。单次准备绑定同一节点，按父槽逐块核对哈希。测试对照实际读块顺序，覆盖跳槽、同秒、32 条父链接、超限、重复哈希、跨过报价槽、分叉和缺块后整次切换来源。前端用 HTTP 返回的同槽、直接父子和跨多块样本复算准备摘要，并在修改父哈希且重算外层摘要后检查拒绝行为。

```sh
(
  set -eu
  samples=$(mktemp -d)
  trap 'rm -rf -- "$samples"' EXIT
  export XONE_LINEAGE_FIXTURE_DIR="$samples"
  (cd dex-router && cargo test --locked --offline -p xone-quote-api \
    --test solana_native_cost solana_preparation_binds_finalized_blocks_and_fails_closed_on_conflicts)
  (cd frontend && node --test test/solana-budget.test.js)
)
```

### Solana 双源签名结算回放

使用本地 `dex-router/test/contracts` 下的 Raydium CPMM、CLMM 和 Orca 执行 Bank、`sbf-runtime` 清单及其绑定的 Python 运行时。从仓库根目录运行以下命令。

```sh
export XONE_SOLANA_PYTHON_PATH="$PWD/integration/artifacts/local/r01-solana-rebuild/python"
export PYTHONDONTWRITEBYTECODE=1
(cd dex-router && cargo test --locked --offline -p xone-quote-api \
  --test solana_paired_execution --test transaction_lifecycle -- --test-threads=1)
(cd frontend && node --test test/receipt-history.test.js test/failed-fee-view.test.js \
  && node test/receipt-history-browser.mjs)
```

浏览器复验需要 Chrome 和 Playwright，可用 `PLAYWRIGHT_MODULE` 指向本地模块。三协议各覆盖双向 ExactIn 和 ExactOut。每格使用测试钱包签名，向本地 Router 提交两次，检查主端点只收到一次发送。见证端在另一份账本上用相同的原程序与签名交易执行，RPC 只响应读取请求。核对成交、费用、付款人余额和两端指纹，重启后再查同一回执。另用受控故障验证回滚、同源拒绝、分歧恢复和旧终局补证。两端均使用本地 LiteSVM，不涉及公链发送或故障域认证。

每格还检查两端各查询一次终局槽位的 `getBlock` 签名列表。模拟节点在账本交易前后各插入一个测试签名，父槽位与当前槽位相差两个槽位。回执中的 `witness.block` 应包含区块哈希、父区块哈希、父槽位、目标签名下标、签名总数和有序列表摘要。成功与回滚交易遇到区块缺失、分叉或签名顺序分歧时应保留原日志，恢复一致后再写入见证。模拟区块仅用于检查读取与比对逻辑。

要核对旧双源回执补验前后的摘要兼容性，沿用上面的 Python 环境，从仓库根目录执行以下命令。测试用两笔本地交易还原旧格式日志，通过管理员接口分别复核成交与失败回执。前端直接读取这两组 HTTP 公开字段，检查摘要、禁止降级和篡改拒绝。临时目录在子进程退出时清理。

```sh
(
  set -eu
  samples=$(mktemp -d)
  trap 'rm -rf -- "$samples"' EXIT
  export XONE_WITNESS_FIXTURE_DIR="$samples"
  (cd dex-router && cargo test --locked --offline -p xone-quote-api \
    --test transaction_lifecycle distinct_witness_required_for_finality_failure_and_legacy_reconciliation)
  (cd frontend && node --test test/solana-intent.test.js)
)
```

### 共享回执日志容量

沿用上面的 Python 环境，在仓库根目录执行。测试用临时目录保存首笔交易和带哈希链的重复观察，将日志填到只剩 128 KiB，重启后检查第二笔提交返回 HTTP 507，文件字节不变，节点只收到第一笔发送。第一笔仍应完成双源核账，重启后可读。钱包场景使用拦截的本地请求，检查容量错误后保留原签名并允许手动复查。

```sh
(cd dex-router && cargo test --locked --offline -p xone-quote-api --lib execution_receipts::capacity_tests && \
  cargo test --locked --offline -p xone-quote-api --test transaction_lifecycle near_full_journal_refuses_a_new_send_but_settles_the_previous_one)
(cd frontend && node test/solana-wallet-browser.mjs)
```

### Solana 双源过期复查

沿用上面的 Python 环境，从仓库根目录执行。见证端仍能查到签名或终局高度尚未超过有效期时，第二笔请求应被容量限制挡住。两端都过期且均查不到签名和交易后，才允许新提交。重启后还可复查第一笔的迟到成交。两端查询结果只代表当时的观察。

```sh
(
  set -eu
  samples=$(mktemp -d)
  trap 'rm -rf -- "$samples"' EXIT
  export XONE_EXPIRY_FIXTURE_DIR="$samples"
  (cd dex-router && cargo test --locked --offline -p xone-quote-api \
    --test transaction_lifecycle dual_expiry_releases_capacity_and_late_finality_recovers_after_restart)
  test -s "$samples/expired.json" && test -s "$samples/recovered.json"
  (cd frontend && node --test test/receipt-history.test.js)
)
```

### Solana 提交前区块复核

同一套 `transaction_lifecycle` 测试还会在本地 Bank 返回带签名的模拟结果或发送回执前暂停响应。只分配一个执行名额，检查三次相同提交共用一次预检和一次发送，并拒绝错报价、错准备摘要、错证据和错交易原文。另覆盖等待方取消、预检失败后明确重试、首个请求中断及重启后按原签名恢复。测试只统计受控节点收到的请求。

模拟结束后的区块哈希复查覆盖高度倒退、超过最后有效高度、观察槽过旧和哈希失效。四种情况均应在写日志和发送前停止。有效高度等于最后有效高度时允许继续，节点收到的最小槽须等于末次观察槽。另在 `dex-router` 运行 `cargo test --locked --offline -p xone-quote-api --lib execution_receipts::signed_solana`，核对写盘后报价过期或视图变化时的本机跳过标记，以及重启后的记录。

沿用上面的 Python 环境，在仓库根目录运行。测试节点在签名后分别返回错误创世哈希、分叉块或缺块。检查主节点和见证节点都没有收到签名交易，发送日志保持为空。恢复一致后允许同一请求提交，重复请求不再调用节点。重启后用拥有相同账本的第三节点替换见证节点，检查拒绝改用新来源。

```sh
(
  set -eu
  samples=$(mktemp -d)
  trap 'rm -rf -- "$samples"' EXIT
  export XONE_PRESEND_FIXTURE_DIR="$samples"
  (cd dex-router && cargo test --locked --offline -p xone-quote-api \
    --test transaction_lifecycle --test solana_paired_execution)
  (cd frontend && node --test test/solana-intent.test.js)
)
```

三协议双向 ExactIn 和 ExactOut 生成 12 份报价、准备结果与公开回执。前端据此检查准备区块摘要和双源指纹。提交前复核和成交后见证分开记录，均为本地受控节点的观察。

新双源回执还核对从账户采集块到实际收录块的父链。测试用本地 Bank 执行原程序，模拟节点把收录槽设为采集槽加 6，两个中间块分别在加 2、加 4 的位置。每端从收录块向前读取这两个中间块。`witness.block.ancestry` 按升序列出采集块和两个中间块，收录块保留在 `witness.block`。同槽收录、两端一致但未连接到准备块的分支、跳过准备块、任一端缺块均须保留原记录。在本地回放中，收录时间和区块关系是模拟的，原程序执行结果与区块关系分开验收。

### Solana 分槽归档与原 SBF 金额对照

先按[固定快照说明](test/source/deployment-catalog/solana-rebuild/README.md)恢复 2026-11-28 的两个归档，设置其中的 `catalog` 和 `bank_directory`。在仓库根目录使用已安装 solders 0.29.0 的 Python 3.11。以下命令将三个池的原始账户和 Clock 交给本地只读 RPC，由常规解析和报价进程生成样本。保留输出目录中的二进制文件以便复核。

```sh
(cd chain-parser-rust && cargo build --locked --bin chain-parser-rust) &&
  (cd dex-router && cargo build --locked --bin dex-router)
out=$(mktemp -d "$PWD/integration/artifacts/local/solana-grid.XXXXXXXX")
tool=integration/tools/acceptance/r01_public_catalog_solana_process.py
python3.11 "$tool" run --catalog "$catalog" --bank-directory "$bank_directory" \
  --clmm-window nearest-three --quote-only --bound-grid --output "$out/bound" &&
python3.11 "$tool" verify-quote-grid --catalog "$catalog" --bank-directory "$bank_directory" \
  --bound-grid --input "$out/bound" > "$out/verified.json"
```

带地址的复验先核对报价与计划绑定，再用原程序和本地合成 SPL 账户按计划限额重新计算。查看 `verified.json` 的 `controlled_spl_settlement_cells` 和每格 `controlled_spl_settlement`，核对最低收款量、最高付款量、付款方、收款方及两个金库的代币原子单位变化。采集命令自身不执行这项复验，证据以 `verify-quote-grid` 输出为准。该结果不证明生产指令、链费净额或真实用户结算。

以下测试逐格核对实际金额恰好满足限额时原程序成功，限额再收紧一个原子单位时拒绝，五个跟踪账户保持原状态。

```sh
XONE_SOLANA_BOUND_RESULTS="$out/bound" python3.11 -B -m unittest discover \
  -s integration/tools/acceptance/tests -p 'test_solana_bound*.py' -v
```

仅核对免地址估算时，两条命令均去掉 `--bound-grid`，使用新的输出目录。三个池分别使用各自的 finalized slot。分槽复验只能证明对应固定输入下的单池金额，不能证明三池同属一个冻结 Bank、跨池最优性或现场时效。

### 带调用者和收款人的计划回放

沿用上面的绝对路径、线程栈、参考依赖和空输出目录。以下命令只访问本地归档和进程内报价接口。

```sh
export XONE_GRID_BALANCES="$out/balances.json"
node integration/tools/acceptance/grid_v2_balances.cjs "$XONE_GRID_REPORTS" "$XONE_GRID_BALANCES" &&
(
  cd dex-router || exit 1
  for mode in fixed_evm_capability_grid fixed_volatile_plan_grid local_bank_plan_grid
  do
    XONE_GRID_OUTPUT="$out/$mode.json" cargo test --locked -p xone-quote-api --test launch_grid "$mode" -- --ignored --exact || exit 1
  done
) &&
python3.11 integration/tools/acceptance/bank_grid_test.py "$out/local_bank_plan_grid.json" \
  "$XONE_LOCAL_BANK_REPORTS/restarted-snapshot.json"
```

`fixed_evm_capability_grid` 要求原始快照生成 46 份计划。另 10 条带地址的 ExactOut 请求必须返回 HTTP 404 和 `NO_ROUTE`，其中 Ethereum、BSC 六条的 `reason` 为 `MISSING_V2_SWAP_STATE`，Base、OP 四条为 `MISSING_RAW_BALANCES`。仅对这些请求另取无地址估算，不允许附带报价 ID、计划或计划哈希。严格模式 `fixed_evm_plan_grid` 可用同一命令单独运行，缺计划时写出错误明细并返回非零。

`fixed_volatile_plan_grid` 从同块归档合约读取 Base 和 OP 两池的双侧余额，单独生成派生快照并核验 8 份计划。派生结果不能替换原始解析记录。`local_bank_plan_grid` 核验本地 16 份计划。以上计划均为报价证据，未签名或广播。

### 补齐同块状态后的 EVM 计划对照

接续上节使用 `fixed_evm_capability_grid.json` 与 `XONE_GRID_BALANCES`。从仓库根目录运行。

```sh
tools=integration/tools/acceptance
export XONE_GRID_PAIRS="$out/pairs.json"
node "$tools/grid_v2_balances.cjs" --pairs "$XONE_GRID_REPORTS" "$XONE_GRID_PAIRS" &&
(
  cd dex-router || exit 1
  for mode in fixed_pair_plan_grid fixed_enriched_plan_grid
  do
    XONE_GRID_OUTPUT="$out/$mode.json" cargo test --locked -p xone-quote-api --test launch_grid "$mode" -- --ignored --exact || exit 1
  done
) &&
python3.11 "$tools/grid_parity.py" "$out/fixed_evm_capability_grid.json" "$XONE_GRID_REPORTS" "$out/plan-vm.json" --run &&
python3.11 "$tools/enriched_grid_test.py" "$out/fixed_enriched_plan_grid.json" "$out/fixed_evm_capability_grid.json" "$out/plan-vm.json"
```

三池回放读取代币余额、储备、最后更新时间、累计价格和锁。两份 Ethereum 归档缺少池的工厂存储槽，使用已固定的创建代码哈希、工厂和代币顺序复算 CREATE2 地址。BSC 读取池的工厂地址。完整回放保留 9 个原始池快照，另对这 3 个池及 Base、OP 两个波动池生成带独立标记的派生快照。结果只用于离线对照，不能代替正常解析进程出具的快照。

### 三链 V2 单池执行回放

若需恢复上游 14 份报告，先准备固定归档和本地构建的解析器、Router。选择尚不存在的输出目录，从仓库根目录运行以下命令，再按上面两节生成余额证明和计划网格。

```sh
export XONE_GRID_REPORTS="$out/r01-public-direct-v2"
python3.11 -B integration/tools/acceptance/r01_fixed_evm_replay.py \
  --out "$XONE_GRID_REPORTS" --parser-bin chain-parser-go/bin/chain-parser-go \
  --router-bin dex-router/target/debug/dex-router
```

使用上节的 `fixed_enriched_plan_grid.json` 和同一份 `XONE_GRID_REPORTS`。在仓库根目录执行，输出文件必须尚不存在。

```sh
(cd dex-router && cargo build --locked -p xone-execution-plan --example direct_v2) &&
node integration/tools/acceptance/direct_v2.cjs \
  "$PWD/dex-router/target/debug/examples/direct_v2" \
  "$out/fixed_enriched_plan_grid.json" "$XONE_GRID_REPORTS" "$out/direct-v2.json"
```

回放覆盖 BSC Pancake V2、Base Aerodrome V2 和 Optimism Velodrome V2 的波动池。每池分别执行两个方向的 ExactIn 和 ExactOut。Rust 按计划复算固定输入与输出，生成 DirectV2Swap 调用。ExactOut 只转入实际需要的数量，未用预算留在付款账户。合约直接从付款人向池付款，收款人直接从池取得输出。池状态变化导致固定金额无法成交时，调用回滚。

每个池和两种代币均从该链同一固定区块的归档恢复运行码和已证明的存储槽。BSC 使用 USDT 和 WBNB，Base 与 Optimism 使用各自的 WETH、USDC 代理及实现。DirectV2 回放直接读取网格使用的归档，无需单独提供 `XONE_BASE_PRESTATE`。程序从恢复后的合约读取池内两种代币余额，与储备对照。测试在隔离链上设置钱包和执行器余额，由合约执行授权、扣款和转账。撤销授权分支直接清空授权槽，避免额外消耗钱包 nonce。

默认模式在设置付款人余额前读取收款人和执行器的初始余额，按余额增量核对实际到账。USDC 的余额最高位是黑名单标志，默认付款人预置余额最多为 2²⁵⁵−1，必须足够支付实际输入。原报价预算和授权仍保留完整 256 位。归档未包含的账户槽在隔离链中按零初始化，不能据此认定主网余额为零。

报告按池记录 `token_model` 和 `token_runtime_sha256`，后者包含两种代币及适用的代理实现代码摘要。准备回放对 Base 和 Optimism 的 USDC 复核完整代理指针、实现代码及区块哈希选择器。核查成交、未授权、过期和相邻不可成交金额的结果只适用于该受控状态，不能证明当前主网版本、生产执行器部署、外部钱包核签或公网结算。

#### 复验历史成交与整笔交易费用

在仓库根目录依次运行。第一步使用本地两份固定归档和上文的 ethers 运行环境，第二步用离线 op-geth 交叉核对第一步的报告。

```sh
report_dir="$(mktemp -d)" &&
node integration/tools/acceptance/direct_v2_op_attributes.mjs > "$report_dir/fees.json" &&
python3.11 -B integration/tools/acceptance/op_historical_fees.py "$report_dir/fees.json"
```

第二步需要 Python 3.11、本机 Go 1.24 或更高版本及已缓存的 Go 模块依赖。预先在 `integration/.runtime/design-review/op-chain-cost-reference/` 下放置 `original-op-geth.tar.gz` 及解压目录 `source/op-geth-79e9d244748a1201fe686ca8a882b5fe7e173348/`。脚本按 `op_chain_cost_vectors.py` 固定的 SHA-256 验证原件并逐文件核对源码，禁用模块代理和工具链下载。

Base 高度 65,027,083 与 Optimism 高度 160,298,309 各有两份节点观察。第一步分别复算区块头、交易根和收据根，核对 93 笔 Type 2 交易的签名身份、有效 Gas 价格和 L1 数据费，含 21 笔回滚。两个区块的 L1 属性存款交易都声明零运营费参数。第二步独立读取双源归档，从累计 Gas 差值取得每笔消耗，以 op-geth 恢复签名者、复算交易哈希、有效 Gas 价格、Fjord 数据费和 L1 Gas 用量，对照收据、整块 Type 2 费用摘要与目标交易费用明细。此步骤不重执行合约或复算池内兑换量。

每块按交易序号和哈希关联一个目标池的成交记录与费用。报告的 `swap` 只描述该池的兑换腿，`transactionFees` 记录包含它的整笔原交易费用，金额单位为 wei。两份观察的成交、费用及根必须一致。反例检查改动签名载荷、其他交易收据、费用字段及成交证据后的拒绝行为。历史交易使用外部执行路径，不能证明 DirectV2Swap 实际成交、付款账户余额差、独立共识终局性或当前主网状态。

#### 复验签名前的节点检查

沿用上节的网格和归档。将交易准备工具作为最后一个参数传入，另外指定新报告文件。

```sh
(cd dex-router &&
  cargo build --locked -p xone-execution-plan --example direct_v2 &&
  cargo build --locked -p xone-execution-preparation --example direct_v2_prepare) &&
node integration/tools/acceptance/direct_v2.cjs \
  "$PWD/dex-router/target/debug/examples/direct_v2" \
  "$out/fixed_enriched_plan_grid.json" "$XONE_GRID_REPORTS" "$out/direct-v2-prepare.json" \
  "$PWD/dex-router/target/debug/examples/direct_v2_prepare"
```

工具通过本机回环 RPC 读取隔离链。回放使用归档时间和映射的区块头，执行器许可仅供本次测试使用。请勿把历史回放结果用作当前钱包的签名依据。

交易准备从独立配置读取链、创世哈希、执行器地址，以及池、执行器、工厂和代币的代码摘要。节点须支持按区块哈希查询历史状态。校验付款人余额、授权和 nonce 后，资金充足的计划会调用 `eth_call` 试执行，再次核对原区块、待处理 nonce 和链身份。余额或授权不足时仅返回阻断原因和观测信息，不生成未签名交易。

交易准备只读查询，不提交交易。隔离链测试程序将准备出的 Type 2 交易交给 Ganache，核对出块后的字段、付款、到账和费用。BSC 仅按 Gas 上限和最高单价预留执行费。

Base 和 Optimism 另需配置费用预言机的代码摘要。节点检查使用同一个区块哈希，按以下方式核算预留金额。

- 把含类型前缀的未签名交易字节传给 `getL1Fee(bytes)`，取得 L1 数据费估计。用同一份字节的长度调用 `getL1FeeUpperBound(uint256)`，取得预留值。两项只计一次。
- 按 Gas 上限调用 `getOperatorFee(uint256)`。执行费预留、L1 数据费预留与运营商费用之和须同时满足用户预算和付款账户原生币余额。

复验依赖[本地 Jovian 合约归档](#base-双池整单执行回放)，使用受控的 L1Block 参数。预言机代码摘要只覆盖预部署地址的运行码。若部署使用代理，还需独立核实代理背后的实现与参数来源。报告中的预留金额仅适用于指定快照。签名、费率和收录区块变化都可能影响实际费用。隔离链回执只扣除本地执行费，未验证主网最终扣费。

#### 临时钱包签名与隔离链结算

沿用上述两个工具、网格和固定回放目录。运行以下命令时无需提供钱包或密钥。

```sh
(cd dex-router &&
  cargo build --locked -p xone-execution-plan --example direct_v2 &&
  cargo build --locked -p xone-execution-preparation --example direct_v2_prepare &&
  cargo build --locked -p xone-simulation --example direct_v2_signed) &&
node integration/tools/acceptance/direct_v2.cjs \
  "$PWD/dex-router/target/debug/examples/direct_v2" \
  "$out/fixed_enriched_plan_grid.json" "$XONE_GRID_REPORTS" "$out/direct-v2-signed.json" \
  "$PWD/dex-router/target/debug/examples/direct_v2_prepare" \
  "$PWD/dex-router/target/debug/examples/direct_v2_signed"
```

测试程序在内存中创建临时钱包。两个 Rust 回放工具先分别检查原计划，再用临时付款地址重新构建计划和交易绑定。要求原收款人、输入与输出数量、调用数据和池状态保持一致，付款人变化后计划摘要和绑定摘要必须更新。

签名核验工具通过标准输入接收本次准备记录和已签交易，核对签名人、交易哈希和完整 Type 2 签名载荷。隔离链使用原始签名字节执行。Base 与 Optimism 的费用复算使用受控 Jovian 参数，按已签字节计算 L1 数据费，和未签名阶段的预留值分开记录。该测试不能证明公网已收录交易或已收取这些费用。

同一笔已签交易在隔离的状态分支上分别执行。一个分支让交易在截止时间后才被打包，另一个分支在签名后撤销授权并在有效期内打包。两个分支都应回滚。恢复原状态后，同一笔交易仍须成交。各分支的交易哈希相同，不能按分支数统计不同交易。

回滚核账限定单笔交易区块。核对回执与父子区块、交易哈希及 Gas 费用，要求日志为空、付款人的 nonce 增加一，代币余额、授权和池储备与各自执行前一致。付款和到账均为零，原生币仍扣除执行费。过期回执只能用于事后核账，不能恢复提交权限。

成交核账也限定在单笔交易区块。签名回放会把重建的计划、池快照和执行器代码摘要交给 Rust 重新绑定，核对签名交易、区块、成功回执和成交前后余额。按事件顺序核对代币转账、储备更新（Sync）和兑换（Swap），并重算日志布隆过滤器。成交和回滚证据互斥。

报告的 `signed.settlement` 记录付款、实收、未用预算、池子转出的手续费和原生币扣款。Pancake V2 的手续费留在池内，因此 `pool_fee` 为零。Aerodrome 和 Velodrome 的波动池会把手续费转到池指定的地址，回放还会核对该地址的余额增量和 Fees 事件。两种模式下，核账均依赖调用方提供可信的区块、池配置和账户快照。

#### 已有余额和独立授权

沿用上面的签名回放命令，在 `node` 前加 `XONE_DIRECT_V2_FUNDING=wallet`，并把输出文件名改成 `direct-v2-wallet.json`。回放仍使用临时钱包。该模式在测试账本预置付款人、收款人和执行器余额，分别验证恰好覆盖支出和高于支出的有限授权。余额或授权比所需金额少一个原子单位时，预检必须阻止生成交易。

以实际支出为扣款依据。计划未用预算和付款人余款分别从计划上限和付款前余额中扣除实际支出。收款人实收按余额增量计算，执行器的两种代币余额都必须保持不变。

授权默认逐笔扣减（`DECREMENT`），包括最大整数授权。如果已确认代币在最大授权时免扣减，可在 DirectV2 节点配置的 `max_allowance_code_sha256` 中登记地址及运行码 SHA-256。每项必须与 `token_code_sha256` 中同地址的摘要相同。节点核对运行码后，准备结果的 `allowance_policy` 会记录卖出代币、摘要与适用规则。应独立保存准备摘要。旧记录缺少授权规则时需重新准备。代理合约还需核实实际实现及升级状态。

将签名回放命令的环境变量设为 `XONE_DIRECT_V2_FUNDING=preserve`，另用新文件保存报告。ExactOut 使用最大授权，WETH 和 WBNB 保留 2²⁵⁶−1，USDC 和 USDT 按实际支出扣减。ExactIn 使用有限授权，三链均按实际支出扣减。两种模式都核对付款人的实际代币扣款。BSC 的 USDT 在扣减授权时另发出 Approval，核对付款人、执行器和剩余额度。

### 八链固定单池金额与计划复验

保留上文 EVM 网格目录为 `evm`，将 Solana 分槽归档使用 `--quote-only --bound-grid` 生成的目录设为 `bound`。两者须采用同一搜索策略版本。沿用前文的 Python 3.11、VM 依赖、固定账户目录与归档路径，从仓库根目录运行。

```sh
result=$(mktemp -d "$PWD/integration/artifacts/local/fixed-matrix.XXXXXXXX")
python3.11 integration/tools/acceptance/fixed_quote_matrix.py \
  --evm-grid-dir "$evm" --evm-reports "$XONE_GRID_REPORTS" \
  --solana-bound "$bound" --catalog "$catalog" --bank-directory "$bank_directory" \
  --output "$result/matrix.json"
```

工具重新执行 EVM 原合约及受控 Solana 原程序，复核带地址计划与收付原子量。每个池须在同一快照和策略下覆盖两个方向的 ExactIn、ExactOut。两份 Ethereum V2 池样本在报告中均保留，按链和协议去重。成功时 `passed` 为真，68 份计划覆盖 64 格。缺项或证据冲突时返回非零，检查 `missing` 和 `errors`。每次使用新输出路径，保留相邻的 VM 执行证据目录。

结果仅覆盖固定单池样本。EVM 有五份派生快照，Solana 三个池使用不同 slot。现场同一冻结 Bank、生产交易指令、实时性能和跨池最优性仍需分别验证。

### 复核固定报价与执行计划的绑定

`grid_commitment.py` 仅适用于上述固定 FAST 样本。离线核验会从请求、快照和已核对的路径重算搜索策略、计划、执行绑定、逐跳结算和报价编号。验收同时检查固定样本的协议视图和完整路线，防止改动工厂、步骤顺序或调用者后重新计算摘要。固定样本或能力版本变化时，应先用原始归档和独立执行结果核对差异，再更新对应摘要。验证摘要本身无法证明来源、主网新鲜度或真实成交。

生成 `fixed_evm_capability_grid.json`、`fixed_enriched_plan_grid.json`、`plan-vm.json` 和 `local_bank_plan_grid.json` 后，保留前文的 `XONE_LOCAL_BANK_REPORTS`，在仓库根目录运行以下篡改回归。

```sh
XONE_GRID_CASE_DIR="$out" python3.11 integration/tools/acceptance/tests/test_grid_commitment.py -v
```

### 用正常解析进程复验五个 V2 池

先用本版 [14 池固定回放](#三链-v2-单池执行回放)生成原始报告，再完成固定归档和派生计划对照。下列命令从仓库根目录执行，`out` 使用 `integration/artifacts/local` 下的绝对路径。运行器校验原始报告和归档摘要，在本机回放同块 RPC，固定 Go 与 Rust 二进制，并通过 HTTP 开发日志传递快照。完整进程报告只接受 Go 解析器产出的基线。派生数据用于核对状态，不注入基线。

原始回放在同一运行中的 Router 上对 9 个状态完整的池分别请求双向 ExactIn 和 ExactOut。其余 5 个池先请求双向 ExactIn，补齐状态后再请求四种报价。正向实收作为反向卖出量，各方向的 ExactIn 实收作为该方向的 ExactOut 目标。缺少这些 HTTP 响应的旧报告须重新采集。每个池的报价须来自同一快照，按各自的请求、有效期和进程策略复算计划与执行绑定，并与原合约金额比对。

```sh
(cd chain-parser-go && go build -trimpath -o bin/chain-parser-go ./cmd/chain-parser) &&
(cd dex-router && cargo build --locked --bin dex-router)
export XONE_GRID_PROCESS_REPORTS="$out/process"
python3.11 "$tools/grid_parser_process.py" "$XONE_GRID_REPORTS" "$XONE_GRID_PROCESS_REPORTS"
```

输出目录须不存在。缺少工厂注册证明时，进程命令返回非零，保留 `manifest.json` 和已通过的单池报告。`parser-fields.json` 中的 `factory_request` 列出按区块哈希绑定的 `eth_getProof` 参数。补件为本地 JSON 文件，顶层 `rows` 数组每项包含 `archive_id`、`block_hash` 和 `proof`，其中 `proof` 是包含双向槽的 RPC 结果对象。向进程命令和下方 Python 核验命令均传入 `--supplement 文件路径`。证明须与原归档区块的状态根一致。

```sh
export XONE_GRID_OUTPUT="$out/process-plans.json"
(cd dex-router && cargo test --locked -p xone-quote-api --test launch_grid fixed_parser_plan_grid -- --ignored --exact) &&
python3.11 "$tools/grid_parser_plans.py" "$XONE_GRID_OUTPUT" "$XONE_GRID_PROCESS_REPORTS" \
  "$XONE_GRID_REPORTS" "$out/fixed_evm_capability_grid.json" "$out/fixed_enriched_plan_grid.json" "$out/plan-vm.json"
```

默认要求 56 条全部通过。若仅缺少明确列出的工厂证明，用新输出路径、为 Rust 命令设置 `XONE_GRID_PARTIAL=1` 并给 Python 核验命令添加 `--partial`，可复核已具备的部分。Rust 只处理四个方向与模式组合齐全的池。Python 另核对缺证池原有的 ExactIn，逐条记录来源和缺项，`full_grid_complete` 仍为假。

**先检查历史证明。** 按[固定块复验准备步骤](test/source/deployment-catalog/README.md#fresh-evm-anchors)安装 `stable-reference` 与 `receipt-root-reference` 两套 Node 依赖。随后可在仓库根目录直接从入库的固定归档生成请求和核验补件，无需 Go、Rust 构建或旧回放目录。第一条 Python 命令离线运行，第二条还会向环境变量 `BSC_RPC_URL` 指定的 HTTPS 历史节点请求 BSC 证明。每条命令使用新的输出目录。

```sh
tools=integration/tools/acceptance
mkdir -p integration/artifacts/local
proof_out=$(mktemp -d "$PWD/integration/artifacts/local/factory.XXXXXXXX")
responses=integration/test/source/deployment-catalog/evidence/ethereum-uniswap-v2-factory-26511767
python3.11 -B "$tools/grid_factory_proofs.py" --from-archives "$proof_out/offline" --responses "$responses" --partial
python3.11 -B "$tools/grid_factory_proofs.py" --from-archives "$proof_out/verified" --responses "$responses" --rpc evm:56 BSC_RPC_URL
```

查看 `summary.json` 的 `complete` 和 `missing`。仅导入 Ethereum 时仍缺 BSC。可将 `requests.json` 中 BSC 的原始请求交给历史节点，把返回的 `2.json` 和已入库的 `1.json` 放在同一个新目录，通过 `--responses` 离线导入。同一请求只能选文件或 RPC 其中一种来源。核验通过后将 `supplement.json` 交给正常进程复验。补件本身不能证明正常进程已完成解析或报价。

若按数值高度逐槽读取，可添加 `--by-number evm:56 --single-slot evm:56`。传输失败时用报错中的链和 `wire id` 定位 `requests.json` 内的分槽请求。HTTP 状态、超时及连接错误与节点返回的 RPC 错误码分开报告，诊断不打印端点或响应正文。即使按高度请求，最终仍按原块的状态根验证。

当历史节点只接受数字高度时，增加 `--by-number evm:56`。只允许从固定归档推导高度，BSC 为 136159243。若单次只能读取一个存储槽，再增加 `--single-slot evm:56`。两项可独立使用。默认的 `request` 保留区块哈希和双向映射键，非默认模式另在 `wire_requests` 记录实际请求。按编号逐槽请求 BSC 时，两个响应分别为 `211.json`、`212.json`。离线导入时使用相同选项和完整的同组原件。先核对每个响应的请求 ID、键、账户证明和存储根，再用归档状态根验证合并后的证明并执行两个方向的 `getPair`。

已有七链固定回放报告和对应 V3 参考时，可单独验证 BSC 缺槽隔离。运行 `python3.11 -B "$tools/grid_bsc_rejection.py" --reports "$XONE_GRID_REPORTS" --go-parser "$PARSER" --router "$ROUTER" --out "$proof_out/rejection"`。本地 RPC 为 BSC 的双向工厂请求返回同一块上仅含代理槽的原始证明。Go 重试须报告 `STATE_STORAGE_REQUEST_COVERAGE`，BSC 不得就绪，四种报价均应返回 503。Ethereum V3 作为健康对照在检查前后均须通过四种报价。该报告的 `strict_coverage_added` 固定为 0。

如果已经生成五池进程原始报告，可使用下列入口同时核对报告。将响应按请求 ID 存为 `1.json`、`2.json`，再导入到新目录。

```sh
python3.11 "$tools/grid_factory_proofs.py" "$XONE_GRID_REPORTS" "$out/requests"
python3.11 "$tools/grid_factory_proofs.py" "$XONE_GRID_REPORTS" "$out/verified" --responses "$out/responses"
```

也可将第二条命令的 `--responses "$out/responses"` 换为 `--rpc evm:1 ETH_RPC_URL --rpc evm:56 BSC_RPC_URL`，两个环境变量分别指定 HTTPS 历史节点。只具备一条链时可只传对应节点并加 `--partial`。核验双向注册槽和状态根后，将 `$out/verified/supplement.json` 作为上述 `--supplement` 参数，重新生成进程报告和计划。跨次回放校验固定输入，每次运行内核对完整报告摘要，勿混用不同批次的报告和派生文件。

### BSC Pancake V2 已终局单池对照

以下命令为 USDT/WBNB 池另取已终局区块。单独记录结果，原固定网格仍须补齐高度 136159243 的两条注册证明。使用普通 Go 解析器和 Release Router，指定新目录和新归档路径。

```sh
python3.11 -B "$tools/bsc_recent_follow.py" --parser-bin "$PARSER" --router-bin "$ROUTER" \
  --archive "$out/source.json.gz" --out "$out/online"
python3.11 -B "$tools/bsc_recent_follow.py" --parser-bin "$PARSER" --router-bin "$ROUTER" \
  --archive "$out/source.json.gz" --sha256 "$SOURCE_SHA256" --out "$out/offline"

python3.11 -B "$tools/bsc_recent_quotes.py" --report "$out/online/report.json" --output "$out/quotes.json"
python3.11 -B "$tools/bsc_recent_quotes.py" --report "$out/online/report.json" \
  --replay "$out/quotes.json" --expected-sha256 "$QUOTES_SHA256"
python3.11 -B "$tools/bsc_recent_quotes.py" --report "$out/offline/report.json" \
  --baseline-report "$out/online/report.json" --replay "$out/quotes.json" --expected-sha256 "$QUOTES_SHA256"
```

第一条从 QuickNode 和 BNB Chain 官方节点读取已终局高度，取较低者并核对区块与回执。QuickNode 提供证明。第二条使用第一条输出的摘要离线复验。两次均检查带调用者和接收方的双向报价、停机拒绝及同盘恢复。第三条使用 PublicNode 和 Alchemy 按区块哈希读取原合约。第四条使用第三条输出的摘要和同一份进程报告离线复核。第五条先用原始进程报告验证合约读数归档，再用同一份证据核对新进程的区块、池状态和报价。保留原始报告和归档的摘要，跨版本复验无需重新访问节点。

连续窗口验收需要在前两条 `bsc_recent_follow.py` 命令中都加 `--window`，并使用新归档与输出目录。三条 `bsc_recent_quotes.py` 命令自动识别报告。采集器查询较低已终局高度之前的 80 个区块，选取最近一次该池成交所在块及前后各一块，逐块读取双源回执。范围内的两个增量块只支持 Sync 和 Swap 配对的成交，不支持同时发生增减流动性。

每个增量核对父块、提交序号、解析器日志中的事件编号和金额、储备、手续费不变量、累计价格与当前报价。中间块必须有成交且报价变化。末块重启使用同一状态核验新视图。独立原合约附录按源和高度保留 17 次调用，三块两源共 102 次。

### Base 同块双池拆单对照

使用 Base 63,180,533 的 Aerodrome Slipstream 和 Uniswap V3 固定池，按归档中的调用者计算 Slipstream 费率。在仓库根目录沿用上文的 `XONE_GRID_REPORTS` 和离线 VM 依赖。两组均使用 20 份网格，分别允许 1,000 次和 12 次分配评估。

```sh
out=$(mktemp -d "$PWD/integration/artifacts/local/base-split.XXXXXXXX")
export XONE_BASE_PRESTATE="$PWD/integration/test/source/deployment-catalog/evm-continuation-v2/anchor-iteration-ee66n2qk/base/prestate-evidence-v2.json"
export XONE_BASE_GRID_OUTPUT="$out/base-grid.json"
export XONE_BASE_LIMITED_GRID_OUTPUT="$out/limited.json"
(
  cd dex-router || exit 1
  cargo test --locked -p xone-quote-api --test mixed_pair_v3_exact_out -- \
    archived_base_bidirectional --ignored --nocapture --test-threads=1
) &&
for sample in base-grid limited
do
  python3.11 integration/tools/acceptance/grid_base_split.py \
    "$out/$sample.json" "$XONE_GRID_REPORTS" "$out/$sample-vm.json" &&
  XONE_BASE_GRID_OUTPUT="$out/$sample.json" python3.11 \
    integration/tools/acceptance/tests/test_grid_base_split.py || exit 1
done
```

每组核对 WETH 与 USDC 两个方向的 ExactIn、ExactOut。按计划逐腿执行原池合约，再将整笔请求分别交给两个池，比较收付原子量。低预算组还核对截断原因。反向 Uniswap V3 回放缺少费用累计槽 `0x2`，VM 根据 getter 定位后将其置零，在 `zero_initialized_fee_growth` 中记录。代币账本与回调为受控测试合约，金额未扣网络费，不证明历史费用累计状态、生产执行或全局最优。

### Avalanche LFJ 单池交易回放

默认模式要求历史 `avalanche-lfj-v21/report.json` 的完整 SHA-256 与 `lfj_commitment.py` 中的原件摘要一致。重新运行解析器与 Router 会产生新的运行记录。需要复验固定业务输入时，可以从仓库根目录单独重放 Avalanche 高度 101,598,757。

```sh
work=$(mktemp -d "$PWD/integration/artifacts/local/lfj-replay.XXXXXX")
export XONE_GRID_REPORTS="$work/r01-public-${work##*/}"
python3.11 -B integration/tools/acceptance/r01_fixed_evm_replay.py --lfj-only \
  --out "$XONE_GRID_REPORTS" --parser-bin chain-parser-go/bin/chain-parser-go \
  --router-bin dex-router/target/debug/dex-router
```

对重新生成的报告，在下方 `lfj_execution.cjs` 执行命令的 `--require-latest` 后追加 `--fixed-inputs`，并在运行 Python 测试前设置 `export XONE_LFJ_FIXED_INPUTS=1 XONE_LFJ_VM="$out/lfj-exec.json"`。此模式复用 `grid_parity.py` 的区块引用、池、正向请求和原合约实收量摘要，另核对链身份、快照来源和历史缺口。输出 `provenance` 记录实际报告、快照、固定输入和六笔交易网格的摘要。`original_report=false` 表示未匹配历史原件。这个模式只验收固定输入与本次执行，不能证明旧报告中的进程日志或二进制身份。

使用前述固定网格的 `XONE_GRID_REPORTS` 目录和本地 Solidity、Ganache 依赖，从仓库根目录执行。脚本使用 Avalanche 高度 101,598,757 的 WAVAX/USDC 克隆合约、实现合约和已归档存储值。测试代币只模拟余额、转账与授权，执行规则使用 Shanghai。测试不会向链上发送交易。

```sh
(
  set -e
  tools="$PWD/integration/tools/acceptance"
  out="$(mktemp -d "$PWD/integration/artifacts/local/lfj-swap.XXXXXX")"
  export XONE_GRID_OUTPUT="$out/lfj-grid.json"
  export XONE_LFJ_SIGNED_VM="$tools/lfj_signed.cjs"
  XONE_LFJ_EXECUTOR_JSON="$(node "$tools/lfj_execution.cjs" --compile-with-runtime)"
  export XONE_LFJ_EXECUTOR_JSON RUST_MIN_STACK=16777216
  (cd dex-router && cargo test --locked -p xone-quote-api --test launch_grid -- fixed_lfj_execution_grid --ignored --exact --nocapture)
  node "$tools/lfj_execution.cjs" "$XONE_GRID_OUTPUT" "$XONE_GRID_REPORTS" "$out/lfj-exec.json" --require-latest
  XONE_LFJ_GRID="$XONE_GRID_OUTPUT" python3.11 "$tools/tests/test_lfj_commitment.py" -v
)
```

每笔订单从同一池状态开始，使用 HTTP 返回的调用数据执行原池 `swap`，核对 64 字节返回值、付款人扣款、收款人到账、池储备和剩余授权。双向 ExactIn 与 ExactOut 四单以外，再检查买入 135 个 USDC 原子单位时跨价格档，以及反向 ExactOut 多到账 1 个 WAVAX 原子单位。每单验证授权不足、超期、身份错配、限额或输入变化、两侧任一代币额外转入池的拒绝行为。

`--require-http` 要求六笔交易各附资金和仿真两份构建结果，检查其摘要并将捕获的调用交给本地 VM。RPC 测试服务读取归档区块、池和代币代码、USDC 代理实现槽及实现代码，使用受控余额、授权及 500,000 Gas 估计。仿真返回值由测试服务提供，再与原池执行收付对照。归档基础费乘以测试 Gas 估计只用于复核计算。未测得主网实际 Gas 消耗。只需复验旧版模板时，取消设置 `XONE_LFJ_SIGNED_VM`，将编译选项换为 `--compile` 并省略 `--require-latest`。

`--require-latest` 还要求每笔具备模拟下一块的预检结果。用 ethers 独立编码类型 2 交易，比对 nonce、费用、调用和区块选择器。Rust 专项另用临时账户检查签名与管理员权限。下一块使用受控区块头及归档池状态，不能证明主网最新状态。复验仅有资金和固定块仿真的旧网格时使用 `--require-http`。

设置 `XONE_LFJ_SIGNED_VM` 时，Rust 专项还会为六笔订单分别生成临时付款人，用新身份重新报价并核验签名。通过标准输入将这些测试交易交给隔离的 Ganache 进程。每笔分别从足额授权和少一个原子单位的授权开始，检查成功和回滚两种回执。核账使用本地出块的实际 Gas 和基础费。模拟 RPC 的预估值、Ganache 的实际扣费和主网费用须分别看待。

该实验复用归档池、受控代币和模拟下一块的时间，虚拟机自行生成区块哈希与高度。先逐笔隔离执行，再将同六笔交易分别打包到两个同高度的本地区块中。每个区块使用不同的授权组合。核账按实际交易顺序重放共享池和账户余额，逐笔检查 nonce、累计 Gas 和事件序号。Ganache 回执按交易为日志编号，脚本保留原编号，并与整块日志逐条比对以取得全局序号。

本地回放日志按高度保存核账结果，复验重复写入、同高度替换、重启及末行写入中断。签名原文不写入网格或日志。多笔核账要求块内全部交易均为同一执行器的已绑定 LFJ 订单，最多 256 笔。日志单条记录含换行最多 65,536 字节，超过限制时整块拒绝写入。本地替换测试无法证明主网交易包含性、分叉选择或最终性。

### Base 与 OP 的标准 V3 签名费用回放

在仓库根目录运行，使用已有的本地 Ganache、Solidity、Uniswap V3 原版合约和 Python 估值依赖。第一个脚本创建受控的原版 SwapRouter、工厂、池及测试代币账本。第二个脚本复用该账本，为两条链分别生成 Isthmus 的源块、后继块、费用属性与金库账户。

```sh
out=$(mktemp -d "$PWD/integration/artifacts/local/op-v3.XXXXXX")
export CARGO_TARGET_DIR="$PWD/dex-router/target"
(cd dex-router && cargo build --locked --offline -p xone-quote-api --example arbitrum_v3_harness) &&
node integration/tools/acceptance/arbitrum_v3.cjs "$out/source" \
  "$CARGO_TARGET_DIR/debug/examples/arbitrum_v3_harness" --build >"$out/source.log" &&
node integration/tools/acceptance/op_v3.cjs "$out/replay" \
  "$CARGO_TARGET_DIR/debug/examples/arbitrum_v3_harness" "$out/source"
```

查看 `$out/replay/report.json`。每个方向都由本地 HTTP 报价和构建，临时账户签名后在历史环境执行，验证实际金额、授权、执行费、L1 数据费及运营商费。钱包回执用受控 RPC 分别提供成功和回滚分支，检查单源与双源结果、缺失项和超限拒绝。区块标识、状态根与节点响应来自测试环境，不能用于证明主网部署或最终性。

上述回放覆盖两链、两种交易类型、两个方向及两种报价方式，共 16 例。复用同一账本可另验 OP 从 Regolith 至 Karst 的九个分叉，每个分叉各执行一次传统交易和一次 EIP-1559 交易。

```sh
node integration/tools/acceptance/op_v3.cjs "$out/forks" \
  "$CARGO_TARGET_DIR/debug/examples/arbitrum_v3_harness" "$out/source" --fork-matrix
```

使用原版 op-geth 生成的受控向量时，在权限受限的临时目录生成文件，通过 `node frontend/test/op-v3-geth.mjs < "$vectors"` 独立核验浏览器费用，结束后删除含签名字节的临时输入。

### 六链标准 V3 报价与签名结算交接

其中 4 份 Ethereum 回滚样本使用[规范编码重建的测试块](../frontend/README.md#ethereum-交易与回执收录核验)。报告用 `canonicalReceiptReplay` 标记这些样本，`ganacheBlockHash` 对应隔离链实际执行的原块，`replayBlockHash` 对应核账使用的测试块。两个哈希必须不同。其余样本不允许携带这些字段。

先完成上面的 Base 与 OP 回放，保留同一个 `out` 目录。以下命令在仓库根目录运行。每次复验使用新的输出目录。

```sh
export XONE_V3_APPROVAL_FIXTURES="$out/v3-approval"
node integration/tools/acceptance/portable_v3.cjs "$out/portable" \
  "$CARGO_TARGET_DIR/debug/examples/arbitrum_v3_harness" &&
python3.11 -B integration/tools/acceptance/v3_execution_handoff.py \
  "$out/portable" "$out/source" "$out/replay" "$out/handoff.json" &&
XONE_V3_HANDOFF_DIRS="$out/portable:$out/source:$out/replay" \
  python3.11 -B integration/tools/acceptance/tests/test_v3_execution_handoff.py
```

Ethereum、Polygon、Avalanche 和 Arbitrum 的标准 V3 路径使用本地 Ganache 账本。Base 和 OP 核签后执行历史模拟，回执由受控节点提供。每条链检查两个兑换方向和 ExactIn、ExactOut，合计 24 格。Base 和 OP 在同一格内分别跑传统交易与 EIP-1559，合计 32 个样本。各笔在本次生成的报价与签名之间核对计划和收付。测试钱包、代币及合约均来自隔离环境，未沿用第二阶段固定主网报价的交易身份，也不提供公链交易或独立故障域证明。

#### Ethereum 标准 V3 调费替换核账

在上面的回放前设置 `export XONE_V3_REPRICE_BROWSER=1` 并配置 Playwright 和 Chrome，可在隔离账本中通过页面执行单节点及双节点复查。两个节点读取同一账本。浏览器仅发起只读查询。

`portable_v3.cjs` 在独立快照中签名执行同 nonce 的替换交易。传统交易和 Type 2 各覆盖双向 ExactIn、ExactOut 的成交和因授权清零而回滚。结果分别写入 `$out/portable/1/replacements.json` 和 `$out/portable/ethereum-type2/replacements.json`。核对时按 `gasUsed × effectiveGasPrice` 复算执行费。付款人兼任费用接收方时，净扣款按 `gasUsed × baseFeePerGas` 计算。回滚样本保留 Ganache 原块哈希，核账使用规范回执重建的测试块。原交易仍为 `PENDING`，只在回退快照后才执行原交易。两种格式共用原有授权检查，仅传统交易导出授权样本。

#### 本地链 31337 标准 V3 回放

在仓库根目录使用新的输出目录。设置 `CARGO_TARGET_DIR`，配置 Playwright 和 Chrome，编译同一版本的报价服务示例。以下命令只在隔离账本中执行，沿用 Rust 的 Cancun 执行上下文和 Ganache 的 Shanghai 本地执行环境。

```sh
export XONE_V3_APPROVAL_FIXTURES="$out/v3-approval"
(cd dex-router && cargo build --locked -p xone-quote-api --example arbitrum_v3_harness) &&
XONE_V3_REPRICE_BROWSER=1 node integration/tools/acceptance/portable_v3.cjs \
  "$out/local" "$CARGO_TARGET_DIR/debug/examples/arbitrum_v3_harness" --local-31337 &&
node frontend/test/v3-approval-browser.mjs --local-31337 &&
python3.11 -B integration/tools/acceptance/v3_approval_handoff.py --local-31337 \
  "$out/local/no-allowance/grants.json" --resets "$out/local/reset-allowance/grants.json"
```

授权场景分别从零额度和已有 1 个最小单位开始。每次归零或授权后重新取价，再用新模板签名和结算。授权浏览器录制文件位于 `$XONE_V3_APPROVAL_FIXTURES/31337`。原交易结果保存在 `$out/local/report.json`，传统交易和 Type 2 调费结果分别保存在 `$out/local/31337/replacements.json` 和 `$out/local/31337-type2/replacements.json`。回滚分支先清零卖币授权，使用规范编码重建的回执测试块复查。以上结果只用于本地验证，单独保存，不计入六链样本。

#### Ethereum 从零授权到兑换结算

上面的回放还会创建一套初始授权为零的隔离账本。每种方向和金额模式都从同一个初始快照开始。先检查未获授权时兑换模拟失败，再在本地执行报价阶段准备的授权调用。授权收录后重新读取账户、池状态和区块头，启动新的本地 Router 实例取价。签名核验和兑换均使用新的交易模板，最后分别核对授权与兑换的回执、费用和剩余额度。

另一套账本先给路由合约授权 1 个最小单位。每次回放先核对归零回执及额度，再从归零块重新取价，按新报价授权。授权收录后再次取价并兑换。归零、限额授权和兑换各占用一个 nonce，三笔交易分别计费。每个卖币的两种金额模式从同一初始快照重放相同的归零调用，因此可得到相同的归零交易哈希。

另外两套账本从 Ethereum 高度 26511767 的[归档](test/source/deployment-catalog/evidence/ethereum-uniswap-26511767.tar.gz)读取 USDC 代理、实现合约和 WETH 的运行码，在原代币地址上分别回放零授权与先归零两条路径。钱包余额、授权、池与流动性在隔离环境中设置，不能据此推断历史持有人的授权或成交情况。

在同一终端中运行以下检查，保留各次采集的 `bundle.json` 文件。四套账本各四组，独立于六链的 32 个样本。离线检查核对摘要与采集的账户状态。签名交易原文不写入摘要，交易哈希、回执和兑换后的余额由回放程序在运行时核验。两端核账读取同一隔离账本，无法证明公网最终性或独立故障域。

```sh
export XONE_V3_APPROVAL_GRANTS="$XONE_V3_APPROVAL_FIXTURES/no-allowance/grants.json"
export XONE_V3_RESET_GRANTS="$XONE_V3_APPROVAL_FIXTURES/reset-allowance/grants.json"
export XONE_V3_USDC_GRANTS="$XONE_V3_APPROVAL_FIXTURES/usdc-no-allowance/grants.json"
export XONE_V3_USDC_RESET_GRANTS="$XONE_V3_APPROVAL_FIXTURES/usdc-reset-allowance/grants.json"
python3.11 -B integration/tools/acceptance/v3_approval_handoff.py "$XONE_V3_APPROVAL_GRANTS" \
  --resets "$XONE_V3_RESET_GRANTS" --usdc "$XONE_V3_USDC_GRANTS" --usdc-resets "$XONE_V3_USDC_RESET_GRANTS" &&
python3.11 -B integration/tools/acceptance/tests/test_v3_approval_handoff.py
```

### Avalanche LFJ 与 Uniswap V3 两跳执行回放

使用 Avalanche 连续解析窗口结束于高度 32,617,510 的归档。将 `archive` 指向含见证和录制 RPC 的同一轮目录。从仓库根目录执行。

```sh
(
  set -e
  archive="$PWD/integration/artifacts/local/avalanche-907e8990.uBXpUz"
  tools="$PWD/integration/tools/acceptance"
  out="$(mktemp -d "$PWD/integration/artifacts/local/lfj-v3.XXXXXX")"
  export XONE_AVALANCHE_WINDOW="$archive/launch-recheck/01-avalanche-lfj-follow/replay/report.json"
  export XONE_AVALANCHE_WITNESS="$archive/avalanche-pool-witness.json"
  export XONE_AVALANCHE_RPC="$archive/record/lfj-rpc-1.json.gz"
  export XONE_AVALANCHE_OUTPUT="$out/quotes.json"
  export XONE_LFJ_V3_SIGNED_VM="$tools/lfj_v3.cjs"
  export XONE_LFJ_V3_BOTH=1
  XONE_LFJ_V3_EXECUTOR_JSON="$(node "$tools/lfj_v3.cjs" --compile)"
  XONE_LFJ_V3_RUNTIME="$(node "$tools/lfj_v3.cjs" --runtime)"
  test -n "$XONE_LFJ_V3_RUNTIME"
  export XONE_LFJ_V3_RUNTIME XONE_LFJ_V3_EXECUTOR_JSON RUST_MIN_STACK=16777216
  (cd dex-router && cargo test --locked -p xone-quote-api --test mixed_pair_v3_exact_out -- archived_avalanche_lfj_v3_multihop --ignored --exact --nocapture)
  python3.11 "$tools/grid_avalanche_paths.py" "$XONE_AVALANCHE_OUTPUT" "$XONE_AVALANCHE_WINDOW" "$out/math.json" --require-build --require-both --require-rpc
  node "$tools/lfj_v3.cjs" "$XONE_AVALANCHE_OUTPUT" "$XONE_AVALANCHE_WINDOW" "$out/vm.json"
)
```

两笔 ExactOut 分别以 BTC.b 和 USDT 付款，中间币为 USDC。独立整数复算限定于归档 LFJ 活跃价格档和 V3 当前流动性区间。正向第一跳交付 1,000,845，第二跳使用 1,000,606，余下 239 个 USDC 最小单位退回付款人。反向第一跳全部交给第二跳。两笔均按最小单位核对授权、扣款和最终到账。回放使用受控代币。V3 费用累计槽 1、2 未归档，回放时按零值建模，仅验证未跨初始化 tick 的成交金额。V3 工厂摘要取自部署目录，无法据此证明线上部署、网络费或主网结算。

设置 `XONE_LFJ_V3_BOTH=1` 后还会以 3,315 个 BTC.b 最小单位和 303,375 个 USDT 最小单位发起两笔 ExactIn，滑点设为 50 个基点。第一跳实收须全部进入第二跳。

`XONE_LFJ_V3_RUNTIME` 启用本地 RPC 和临时身份验签专项。USDT 代理、实现和 V3 工厂的代码取自 Go 高度 99,661,976 的测试归档，用于核对部署摘要。报价与两池状态仍取自 32,617,510。账户资金、授权、Gas 估计和下一块区块头均由测试服务提供，无法作为报价块完整部署或主网最新状态的证据。只复验模板时，跳过设置 `XONE_LFJ_V3_RUNTIME` 并省略 `--require-rpc`。若只需原有两笔 ExactOut，再取消设置 `XONE_LFJ_V3_BOTH` 并省略 `--require-both`。

上述 Rust 专项通过标准输入把五笔临时签名交易交给 `lfj_v3.cjs --signed`。除原四笔外，第五笔以 331,500 个 BTC.b 最小单位执行 ExactIn，使前序交易引起的价格变化能反映在实际到账量上。每笔分别在隔离的本地 Ganache 状态下执行成功和回滚两种场景。回滚仍消耗 Gas 并递增 nonce，代币余额和授权应保持不变。

随后从相同池快照生成两个同高度、不同交易顺序的本地区块。每个分支分别让一名不同的付款人少授权一个最小单位。Rust 按区块顺序检查回执和两池事件，再用整块首尾余额核对每个共享账户。即便一笔交易回滚，同一收款人和池的余额仍可能因其他交易而变化。日志专项检查分支替换、重启、截断尾部和损坏记录。临时签名不写入报告或核账日志。查看专项标准输出获取核账结果，`vm.json` 只记录随后执行的四笔固定调用。

连续区块专项复用这五笔签名。先设置所有付款人的余额与授权，再从同一个父块分出两条链。每条链先执行两笔 ExactOut，再在下一块执行三笔 ExactIn，期间不重置资金、池或授权。检查父哈希、高度、跨块余额、实际成交与回滚费用，并在重启后复核分支替换和旧后代撤销。

LFJ 单池和双跳签名专项还会用同一批临时交易验证 `POST /v1/transactions/lfj/receipt`。简化代币用例在本地节点响应中补入 ERC-20 事件，用于构造可控的异常与恢复场景。

另一路隔离回放加载归档代币字节码。单池使用 WAVAX 和 USDC，双跳使用 BTC.b、USDC 和 USDT。两条路径各自加载对应版本的 USDC 实现。双跳的 USDT 代理与实现代码来自单独的归档。测试设置资金、授权和代理指向，未恢复完整主网代币状态。核账使用本地执行产生的转账和池事件，重新构造受控 Coreth 区块头及交易与回执承诺。该结果只覆盖本地合约执行与接口核账，未访问主网钱包。

外部回执专项还会按交易索引模拟 `debug_traceCall` 与区块末余额读取，核对单池和双跳的费用、代币流向及退款。另用临时日志复验重启后按绑定摘要重新查询、保留检查要求、回执替换与消失、尾部截断恢复及完整记录损坏拒绝。受控节点提供的账户数据只用于验证接口行为。

同一专项还构造 Coreth 五字段账户叶和两个不同高度的 `finalized` 头，核对执行器代码哈希、付款人原生余额和 nonce、结算头祖先链与日志升级。Rust 库测试 `archived_coreth_accounts_require_the_successor_state_root` 单独验证高度 99,656,725 的归档账户，使用 99,656,733 的结算状态根。该用例只验证账户叶，不采信该归档中的代币存储槽。

单池和双跳专项的 `checkTokenProof` 用例根据本地 VM 执行后的余额构造分区存储树，用归档运行码绑定合约和代理实现，覆盖成功、回滚、篡改和重启。可在 dex-router 目录单独运行 `cargo test --offline --locked -p xone-quote-api --lib archived_coreth_token_proofs_at_99661976`，用 99,661,982 的结算状态根核对 99,661,976 的 6 条 WAVAX、3 条 USDC 和 3 条 USDT 归档余额，含零余额。BTC.b 的存储证明仅在受控双跳用例验证。

开启 `checkAllowance` 后，单池和双跳专项会检查实际扣减、回滚后授权不变和重启后保留检查。与 `checkTokenProof` 组合时，还要验证卖币的剩余授权。测试树只对嵌套映射的最终键应用 Coreth 分区规则。使用上述 `XONE_AVALANCHE_RPC` 环境变量，在仓库根目录运行 `node integration/tools/acceptance/lfj_allowance_layout.cjs` 可独立复核存储位置。脚本在本地 Ganache 加载归档合约，写入测试值后通过 WAVAX、BTC.b、两个 USDC 版本及 USDT 的 `allowance` 方法读取。该检查验证合约布局，未验证主网钱包的实际授权。

同一组临时签名还用于 `checkPending` 用例。模拟两个节点对同一笔尚未打包交易的观测，分别篡改签名原文、交易字段与绑定，检查获取原文期间回执出现、双节点状态不一致和强证明缺少回执时的错误。日志恢复用例按未见交易、待打包、成交、失去原回执、重新打包后回滚的顺序复查同一个哈希。仅失去已观察到的回执才计入这组用例的重组次数。

验签登记专项由 Avalanche 单池、双跳和下文 Base 双池的签名用例共同执行。测试在核签请求中开启 `persistBinding`，检查失败时日志不变、重试不重复追加、日志不含签名原文。在首次查询回执前关闭构建服务，再用空报价缓存和原日志启动查询服务。只提交交易哈希和绑定摘要，验证错误摘要被拒绝，并从待打包跟踪到已收录。检查 `SIGNED_BUILD` 对应原报价 ID，且没有将登记视为广播或最终性证据。

同一批用例也检查 `POST /v1/transactions/evm/tracked`。重启后从链标识找回已登记交易，确认默认列表不读取节点。Avalanche 单池和双跳分别按每页两笔遍历全部登记，再用前两笔检查单项失败隔离与限流续查。Base 两种订单分别检查待打包、双节点不一致时保留原记录及后续成交。用 `cargo test --offline --locked -p xone-quote-api --lib evm_receipt::tracked` 单独检查分链参数和首笔前与处理中途的超时判定。

核签与登记页面的联调可在仓库根目录设置 `export XONE_EVM_REGISTRATION_CHECK="$PWD/frontend/test/evm-registration-contract.mjs"` 后运行同一批签名专项。此开关让本地测试进程通过标准输入将临时钱包生成的交易和 Router 返回的构建、核签、登记结果交给前端函数。测试核对请求字段、交易绑定及登记选择，不保存签名原文。只使用仓库内的测试脚本与临时合成交易。另用 `node frontend/test/evm-registration-browser.mjs` 验证页面交互。

签名专项也会把本地合成交易作为模拟钱包的 `eth_signTransaction` 响应，逐项检查发给钱包的 type 2 交易，并将前端计算的交易哈希与测试钱包的结果对照。历史报价回放将时钟固定在有效期内。浏览器脚本使用受控报价和钱包，检查签名与发送给 Router 的确认步骤。两项检查均无法证明真实钱包支持仅签名，或用户能在 5 秒内完成确认。

钱包复查回放复用各签名专项编译出的执行器运行码。模拟钱包按请求参数返回受控的区块、余额、nonce 和调用结果，前端核对执行器代码摘要与调用返回的金额。Base 固定输入样本保留原报价区块余额不足的记录，成功路径模拟钱包节点在后续区块看到已补足的余额。余额不足路径应在请求钱包签名前停止。此处的模拟调用返回值来自测试数据，真实合约执行由各链 VM 专项另行核对。

在本地 VM 专项中，[钱包状态复查](tools/acceptance/evm_wallet_vm.cjs)使用临时签名交易解出的参数，调用与页面共用的 [verifyEvmWalletState](../frontend/src/evm-wallet.js)。测试适配器核对本地块哈希并按块高读取 Ganache，检查前后链头一致。代码、余额、交易计数和 `eth_call` 的返回值均来自本地 VM。测试使用归档合约和受控资金，分别核对足额授权时的模拟收付、少一个原子单位授权时的调用回滚。Base 固定输入另在隔离快照中补足原生币，复查后还原原始资金条件。

浏览器测试负责报价锚点、期限和钱包确认。本地 VM 有自己的区块高度和哈希，仅验证这些交易在选定本地状态的执行结果。回滚分支会在复查拒绝后继续向隔离 VM 送入同一份测试交易，以核验实际回滚和费用。不会向外部网络提交交易。

如需从主报价表单开始复验，在设置 `XONE_EVM_REGISTRATION_CHECK` 后再执行 `export XONE_EVM_FLOW_CHECK=1`。需要 Chrome 和 Playwright，可用 `PLAYWRIGHT_MODULE` 指定模块目录。Rust 签名专项为浏览器提供同一 Router 的币对选项、原始报价请求和各步响应。浏览器加载原页面，选择币对、填入交易条件和费率，点击「获取报价并复查费用」，再分步请求钱包签名和确认登记。测试在本地拦截 HTTP 请求并核对请求体，不连接真实钱包或向外广播。

Base 的[模拟钱包](../frontend/test/evm-base-wallet-rpc.js)用系统 `tar` 从仓库归档读取 WETH、USDC 代理及实现代码。测试为临时付款人和本地执行器构造账户树、存储证明和最新区块头。报价块的签名资金报告不足时，页面须关闭广播。足额时另行回放广播前授权证明被改动的情况，验证无发送、无本机提交记录。

Avalanche 签名回放还使用仓库内的合约代码样本，双跳路径需设置 `XONE_AVALANCHE_RPC` 以读取历史代理实现。每笔订单分别回放正常提交和广播前代码变化。单池改变卖币代码，双跳改变中间币 USDC 代码。后一种情况下，页面应清除签名原文，不发送交易，也不创建本机广播记录。

#### Avalanche LFJ 授权预检回放

沿用上文单池与双跳的本地合约、归档、Chrome 和 Playwright 配置。在仓库根目录设置 `XONE_GRID_REPORTS`、`XONE_AVALANCHE_WINDOW`、`XONE_AVALANCHE_WITNESS` 和 `XONE_AVALANCHE_RPC` 后运行。两个 Rust 专项共用一个临时目录保存未签名材料，原有签名通过标准输入交给核签脚本。

```sh
(
  set -e
  tools="$PWD/integration/tools/acceptance"
  out=$(mktemp -d)
  trap 'rm -rf -- "$out"' EXIT
  export XONE_LFJ_PREFLIGHT_DIR="$out/preflight"
  export XONE_LFJ_APPROVAL_RECEIPT_DIR="$out/approval-receipts"
  mkdir "$XONE_LFJ_PREFLIGHT_DIR" "$XONE_LFJ_APPROVAL_RECEIPT_DIR"
  export XONE_GRID_OUTPUT="$out/single.json" XONE_AVALANCHE_OUTPUT="$out/mixed.json"
  export XONE_LFJ_SIGNED_VM="$tools/lfj_signed.cjs" XONE_LFJ_V3_SIGNED_VM="$tools/lfj_v3.cjs"
  export XONE_EVM_REGISTRATION_CHECK="$PWD/frontend/test/evm-registration-contract.mjs"
  export XONE_EVM_FLOW_CHECK=1 XONE_LFJ_V3_BOTH=1 RUST_MIN_STACK=16777216
  XONE_LFJ_EXECUTOR_JSON=$(node "$tools/lfj_execution.cjs" --compile-with-runtime)
  XONE_LFJ_V3_EXECUTOR_JSON=$(node "$tools/lfj_v3.cjs" --compile)
  XONE_LFJ_V3_RUNTIME=$(node "$tools/lfj_v3.cjs" --runtime)
  export XONE_LFJ_EXECUTOR_JSON XONE_LFJ_V3_EXECUTOR_JSON XONE_LFJ_V3_RUNTIME
  (cd dex-router && cargo test --locked -p xone-quote-api --test launch_grid -- fixed_lfj_execution_grid --ignored --exact)
  (cd dex-router && cargo test --locked -p xone-quote-api --test mixed_pair_v3_exact_out -- archived_avalanche_lfj_v3_multihop --ignored --exact)
  node --test frontend/test/lfj-approval.test.js
  node frontend/test/lfj-approval-browser.mjs
  node frontend/test/lfj-approval-vm.mjs
  node --test frontend/test/lfj-approval-receipt.test.js
  node frontend/test/lfj-approval-receipt-browser.mjs
)
```

浏览器测试核对最新区块预检返回的报价、执行器及授权金额。下载的调用在隔离的 Ganache 账本上使用归档代币合约执行。测试使用受控余额和授权，不提供主网资金证明。

单池和双跳回放共生成 11 组、88 份授权回执样本。调费场景先验签原待打包交易，再核对替换交易的序号、调用和费用。浏览器分别检查共同 finalized 高度正常推进、倒退和同高哈希冲突。

在仓库根目录执行 `export XONE_EVM_HISTORY_CHECK="$PWD/frontend/test/evm-history-contract.mjs"` 后运行上述 Avalanche 单池、双跳和下文 Base 签名专项，可同时检查前端与 Router 的数据格式。测试从日志列表选出成交记录，将交易哈希和绑定摘要交给对应的单笔回执接口，再通过标准输入把两次接口响应交给页面使用的校验与展示函数。浏览器交互可另用 `node frontend/test/evm-history-browser.mjs` 检查，浏览器用例采用受控响应。

要把核签时的预览与同一笔回执对照，需同时设置上述 `XONE_EVM_REGISTRATION_CHECK` 和 `XONE_EVM_HISTORY_CHECK`，并在每组专项启动前单独执行 `export XONE_EVM_RECONCILIATION_DIR="$(mktemp -d)"`。临时目录以交易哈希和绑定摘要索引公开的核账字段，不写入交易原文。测试重启 Router 后按同一组键查询，先核对待打包交易，再核对收录后的结算与费用。列表和带证明的回放使用独立日志，分别从登记状态复核。

同一专项还会删除测试客户端传入的本地预览字段，仅使用重启后单笔回执中的 `registrationReview` 恢复核账。测试独立对照登记时的前端摘要，重算实际支出和到账差额，并检查原始预览与恢复信息不一致时会拒绝核账。临时目录只用于测试对照，服务端恢复只依赖登记日志。

批量刷新用例还覆盖 `checks` 的首次启用和重启恢复。Base 在待打包时开启双节点逐池核账，重启后让见证节点在两池间错分一个原子单位，检查拒绝写入并在两端一致后恢复。Avalanche 从登记记录开启终局与代币证明检查，分别用错误余额、账户证明、代币存储证明及不足的终局证据验证失败时日志不变，再通过单笔接口复核已保存的检查项。

Base 的严格终局用例从登记记录启用 `checkFinality`，按两个节点的初始较低标签核对公共头，重启后从单笔与批量入口检查锚点。反例包括两端报告相同断链、两端同时切换到绕过已保存锚点的连续分叉、父哈希正确但子块间隔为三秒、规范链复查不符、标签回退以及超过 64 个高度。区块头和节点报告由本地夹具生成，不能作为 L1 终局证据。

Base 账户证明用例用受控 Jovian 原生币账本构建账户树，将状态根写入重算的区块头。除损坏证明节点外，测试还生成证明本身有效、付款人余额或 nonce、金库余额或执行器代码哈希与交易不符的区块。批量复查同时启用账户证明、逐池核账和严格终局检查，验证重启后见证节点返回错误证明时日志保持不变。

Base 代币证明用例在同一状态根下构建 WETH、USDC 代理及其实现账户，核对块尾余额与剩余额度。单独运行 `node tools/acceptance/base_token_layout.cjs`（在 `integration` 目录，设置 `XONE_BASE_PRESTATE` 指向 Base 的 `prestate-evidence-v2.json`）可在本地 Ganache 加载归档字节码与代理槽。脚本写入测试账户的余额与授权，再调用两个合约的 `balanceOf` 和 `allowance`，覆盖零值、宽整数及最高位。回执证明来自受控账本，未连接主网验证实际交易。

### Base Slipstream 单池执行回放

从仓库根目录运行，沿用固定网格的 `XONE_GRID_REPORTS`、`XONE_BASE_PRESTATE`、`RUST_MIN_STACK` 和本地 VM 依赖。使用 Base 高度 63,180,533 的 WETH/USDC 池和归档调用者。单池交易通过 [BaseSlipstream](../dex-router/evm/BaseSlipstream.sol) 的 `executeSlipstream` 执行，双池拆单仍使用原合约的 `execute`。

```sh
(
  set -e
  tools="$PWD/integration/tools/acceptance"
  out=$(mktemp -d "$PWD/integration/artifacts/local/base-slipstream-single.XXXXXXXX")
  export XONE_BASE_SLIPSTREAM_GRID_OUTPUT="$out/slipstream.json"
  export XONE_BASE_FEE_ORACLE="$tools/base_fee_oracle.cjs"
  XONE_BASE_SLIPSTREAM_EXECUTOR_JSON=$(node "$tools/base_execution.cjs" --compile-slipstream-with-runtime)
  export XONE_BASE_SLIPSTREAM_EXECUTOR_JSON
  (cd dex-router && cargo test --locked -p xone-quote-api --test mixed_pair_v3_exact_out -- \
    archived_base_slipstream_single_grid --ignored --test-threads=1)
  python3.11 "$tools/base_slipstream.py" "$XONE_BASE_SLIPSTREAM_GRID_OUTPUT" \
    "$XONE_GRID_REPORTS" "$out/slipstream-exec.json" --revm-input "$out/slipstream-revm.json"
  export XONE_BASE_SLIPSTREAM_SIGNED_IMAGE="$out/slipstream-revm.json"
  python3.11 -B "$tools/tests/test_base_slipstream.py"
  (cd dex-router && XONE_BASE_REVM_GRID="$XONE_BASE_SLIPSTREAM_GRID_OUTPUT" \
    XONE_BASE_REVM_INPUT="$out/slipstream-revm.json" \
    XONE_BASE_REVM_OUTPUT="$out/slipstream-settlement.json" \
    cargo test --locked -p xone-simulation --test base_split_replay -- \
      archived_slipstream_matches_ganache --ignored --exact --nocapture --test-threads=1)
  (cd dex-router && cargo test --locked -p xone-quote-api --test mixed_pair_v3_exact_out -- \
    synthetic_base_signed_slipstream --ignored --exact --nocapture --test-threads=1)
)
```

测试将 Rust 生成的未签名交易放入本地 EVM，使用归档池代码和存储、模拟代币账本及授权。双向 ExactIn 和 ExactOut 分别覆盖三档零滑点金额和一档 50 bps 滑点金额，共 16 笔。ExactOut 分开核对输入预算、最高授权、实际支付和剩余授权。

报告的 `simulated_reverts` 记录授权不足和限额失败的错误选择器、代币写入次数及 REVERT 路径。`eth_call` 会丢弃所有写入，因此只用于验证模拟执行。执行器地址仅在隔离的本地环境中使用。该测试不连接用户钱包，不部署公链合约，也不广播交易。

独立 REVM 回放从相同固定块的归档重建调用，逐笔核对 HTTP 绑定、交易返回值、付款人支出、收款人实收、剩余预算和授权。Ganache 从成功调用的写入轨迹重建池的最终变化，REVM 从执行后的状态读取变化。`pool_storage_delta` 按池地址和存储槽索引，每项依次保存十进制的原值与最终值。多次写入同一槽时只比较最终结果，恢复原值的槽不计入。两套虚拟机在此步骤中都使用测试代币账本。

单池专项分别检查普通构建、固定块资金与授权、仿真和费用估算。HTTP 节点使用本地受控响应。归档报价保留原调用者。核签专项使用临时测试钱包和对应的费率上下文，检查签名、登记、重启后查询和模拟回执。

设置 `XONE_BASE_SLIPSTREAM_SIGNED_IMAGE` 后，[本地签名执行](tools/acceptance/base_signed.cjs) 加载单池归档以及原 WETH、USDC 代理和实现运行码。测试设置资金、授权和临时账户的费率上下文。在两个独立的本地分支中分别执行同一份签名，成交分支按最高输入授权，回滚分支授权比实际所需少一个最小单位。两次执行均在恢复快照前读取已出块的交易和父子状态。

本地 Shanghai 区块只扣执行费。Jovian 的 L1 数据费和运营费通过另行构造的 OP 区块与回执复算。未设置单池归档变量时只验证受控接口和合成回执。以上流程均不能证明该交易在 Base 主网发生过。

### Base 双池整单执行回放

沿用上节环境变量 `XONE_BASE_PRESTATE`、`XONE_GRID_REPORTS` 和 `RUST_MIN_STACK`。从仓库根目录运行。此步骤编译专用执行合约，并在同一虚拟机中恢复 Base 高度 63,180,533 的两个池，使用 Rust 绑定的原始交易数据执行两腿。

```sh
(
  set -e
  tools="$PWD/integration/tools/acceptance"
  out=$(mktemp -d "$PWD/integration/artifacts/local/base-execution.XXXXXXXX")
  export XONE_BASE_GRID_OUTPUT="$out/base-grid.json"
  export XONE_BASE_LIMITED_GRID_OUTPUT="$out/limited.json"
  export XONE_BASE_FEE_ORACLE="$tools/base_fee_oracle.cjs"
  XONE_BASE_SPLIT_EXECUTOR_JSON=$(node "$tools/base_execution.cjs" --compile-with-runtime)
  export XONE_BASE_SPLIT_EXECUTOR_JSON
  (cd dex-router && cargo test --locked -p xone-quote-api --test mixed_pair_v3_exact_out -- \
    archived_base_bidirectional --ignored --nocapture --test-threads=1)
  for sample in base-grid limited
  do
    python3.11 "$tools/base_execution.py" "$out/$sample.json" "$XONE_GRID_REPORTS" "$out/$sample-exec.json" \
      --require-http --revm-input "$out/$sample-revm.json"
    (cd dex-router && XONE_BASE_REVM_GRID="$out/$sample.json" \
      XONE_BASE_REVM_INPUT="$out/$sample-revm.json" \
      XONE_BASE_REVM_OUTPUT="$out/$sample-settlement.json" \
      cargo test --locked -p xone-simulation --test base_split_replay -- \
        archived_splits_match_ganache_and_reject_incomplete_state --ignored --exact --nocapture --test-threads=1)
  done
  (cd dex-router && XONE_BASE_SIGNED_IMAGE="$out/base-grid-revm.json" \
    cargo test --locked -p xone-quote-api --test mixed_pair_v3_exact_out -- \
      synthetic_base_signed_split --ignored --exact --nocapture --test-threads=1)
)
```

`--require-http` 要求每单均提供普通构建、固定块资金检查、固定块仿真和费用估算四份 HTTP 结果。资金检查使用本地 RPC 桩，ExactIn 模拟零授权，ExactOut 模拟足额授权。仿真使用足额授权的桩，测试链头和 Gas 估算披露。虚拟机使用相同的 HTTP 交易数据执行原池合约，逐项核对收付与桩返回的金额。

[费用参考工具](tools/acceptance/base_fee_oracle.cjs) 使用本地 `integration/.runtime/design-review/op-karst-reference/source/optimism-60360273aada79572fe2212497de578ad2fa249b/op-node/rollup/derive/jovian_upgrade_transactions.go` 中的 GasPriceOracle 和 L1Block 字节码。测试使用受控 Jovian 参数，验证费用输入编码与计算。测试的 Gas、费率、nonce、账户余额和分叉选择不代表 Base 历史区块的真实费用环境。

`synthetic_base_signed_split` 使用临时钱包和对应的 Slipstream 费率上下文，离线验证签名与原模板是否匹配。指定 `XONE_BASE_SIGNED_IMAGE` 后，测试把核签通过的交易经标准输入交给[本地执行脚本](tools/acceptance/base_signed.cjs)。脚本先验证归档区块头、WETH、USDC 代理及其实现的账户与存储证明，再在内存 Ganache 中恢复两池与这些代币合约，分别执行足额授权和少一个最小单位授权的场景。归档网格继续使用原始调用者。临时钱包的执行结果单独统计，不向外部节点发送交易。

临时钱包继承归档调用者在 Slipstream 费用合约中的费率配置。签名回放使用归档代币字节码。测试设置池的代币余额、付款人资金和授权、执行器余额与本地区块环境。未签名网格仍使用简化代币账本。本地 EVM 仅计执行费，Base 的 L1 数据费和运营费另用上面的费用参考工具复算。

[交易前后证明核验](../dex-router/crates/quote-api/tests/mixed_pair_v3_exact_out/base_signed_proofs.rs)重算本地 Shanghai 父子区块头、交易根和回执根。子块只有这笔签名交易，因此可分别从父块和子块的状态根核对付款人、收款人、执行器与两个池的相关代币余额、剩余授权和 USDC 实现槽。这里验证的是本地执行的状态变化。

Ganache 7.9.2 对失败回执的状态使用单字节 `0x00`。本地上海回放只按该版本的编码核对回滚回执根。下述 Jovian 夹具与生产回执校验仍按标准 RLP 整数零编码为 `0x80`。

[待打包用例](../dex-router/crates/quote-api/tests/mixed_pair_v3_exact_out/base_pending.rs) 在 ExactIn 与 ExactOut 下分别检查单节点和双节点观测。用同一付款人重新签署 Gas 不足或改动调用数据的交易，验证服务拒绝这两种请求。另检查原文与字段冲突、查询期间出现回执、重启后保留双节点和待打包检查、成交回执消失及重新打包后回滚。

同一测试还将签名交易和 L1 属性存款放入[合成 Jovian 区块](../dex-router/crates/quote-api/tests/mixed_pair_v3_exact_out/base_receipt.rs)。每次从没有报价缓存的新服务实例调用 `POST /v1/transactions/base-split/receipt`。WETH 与 USDC 两个方向分别覆盖 ExactIn 和 ExactOut，检查成功、回滚、未观测、权限、区块替换、签名、绑定、代码、交易根、回执根、存款 nonce、逐腿转账、费用和数据占用量。成功时 `unspentLimit` 以签名调用中的输入上限为准，可能小于原始报价请求的预算余量。回执和区块由本地 RPC 桩提供，不证明主网收付或最终性。

启用 `XONE_BASE_SIGNED_IMAGE` 后，另将同笔签名交易在 Ganache 中实际产生的日志与 Gas 用量放入受控 Jovian 区块，重建交易根、回执根和区块头。重启后通过回执接口开启 `checkTokenProof`，用 Ganache 实测的交易前后代币余额和授权额度响应节点查询。成交时核对两池的 `Swap`、四条 `Transfer` 和逐池收付，回滚时核对零收付及额度不变，两种情况均检查执行器保留原有余额。

Ganache 本地账本只扣 Shanghai 执行费。HTTP 用例单独设置原生币初始余额，按实测 Gas 和受控 Jovian 参数复算付款人及费用账户的余额变化、L1 数据费、运营费和退款。另构造缺失、重复、提前或字段错误的池事件，重新计算区块承诺后检查接口是否拒绝。余额反例包括两池合计正确但分配错误、执行器余额异常和授权扣减错误。

每种模式还覆盖 19 个余额和恢复场景。测试反复打开临时日志文件，检查相同观测幂等、回执消失和重新出现、换块、费用收款方与付款人地址重合、金库错账及余额或 nonce 不符。块中交易后再放入同一付款人的另一笔签名交易，要求按下一笔交易的索引读取状态。单独运行 `cd dex-router && cargo test --locked -p xone-quote-api --lib execution_receipts::tests` 可检查混合日志恢复、旧版 Solana 记录、并发旧写、损坏和重放。

[双节点用例](../dex-router/crates/quote-api/tests/mixed_pair_v3_exact_out/base_witness.rs) 在两个本地 HTTP 端口分别提供模拟 RPC。每种模式验证单节点升级、检查点高度差、共同高度哈希、相邻区块父哈希、同额转账但账户余额不同、节点不可用和恢复时防降级。错误响应须保持日志内容不变。该测试不依赖外部服务，两个模拟端口不能代替独立故障域现场验收。

`--revm-input` 导出原池账户、执行器和代币运行代码、交易与 Ganache 执行结果。导出时核对合约读取和写入的存储槽，包括首次写入前未读取的槽。除上述反向费用累计槽外，缺少原池存储值时停止。随后由 [REVM 回放](../dex-router/crates/simulation/tests/base_split_replay.rs) 从初始状态独立执行每单，检查调用者扣款、收款人到账、两个池的收付、剩余授权和未花预算，逐项与 Ganache 对照。两个引擎使用相同的受控账本和 Shanghai 规则。此处的 Gas 只用于本地执行核对，不代表 Base 网络实际收费。

仅覆盖 WETH 与 USDC 的两个固定池以及普通账户直接调用。执行者和 Slipstream 费率对应的交易发起者必须一致。授权对象为该执行合约，ExactIn 按指定卖出量授权，ExactOut 按最高可支付金额授权。合约按计划顺序执行，每次只允许当前池回调扣款，未用输入留在调用者账户。代币余额、授权和执行器地址为本地模型，未部署到主网。

### Ethereum 同块双跳对照

沿用前文的 `XONE_GRID_REPORTS`、`XONE_GRID_PAIRS` 和 `RUST_MIN_STACK`。仅需两份 Ethereum 报告及生成三池证据所用的归档。使用新的输出目录避免覆盖已有证据。

```sh
out=$(mktemp -d "$PWD/integration/artifacts/local/eth-multihop.XXXXXX")
(
  cd dex-router || exit 1
  XONE_GRID_OUTPUT="$out/fixed_eth_multihop_grid.json" cargo test --locked -p xone-quote-api --test launch_grid fixed_eth_multihop_grid -- --ignored --exact
) &&
node integration/tools/acceptance/grid_v2_multihop.cjs "$out/fixed_eth_multihop_grid.json" "$XONE_GRID_REPORTS" "$out/multihop-vm.json" --require-protection &&
python3 integration/tools/acceptance/multihop_commitment.py "$out/fixed_eth_multihop_grid.json" "$out/multihop-vm.json" --require-protection
```

将 Ethereum 高度 26511767 的 DAI/WETH 和 USDC/WETH 两池合为本地派生快照。两条方向都经 WETH 中转，分别固定卖出 100 个源代币和买入 100 个目标代币。ExactOut 另检查刚好够用的输入上限和少一个原子单位的请求。离线执行使用原池代码与标准代币模型，未签名或广播。

严格模式额外要求双向各三笔 37 基点滑点保护。ExactIn 的最低收款向下取整。ExactOut 的最高支出按预期输入乘 1.0037 向上取整，再受请求预算限制。两笔预算分别比该取整值多、少一个原子单位，未花费部分留在调用者账上。回放先验证边界可成交，再把条件向不利方向移动一个原子单位，确认放宽保护时原池仍能成交，启用保护时由测试合约拒绝。复核只有四笔零滑点报价的旧归档时可省略 `--require-protection`。

### 最佳兑换量本地交接验收

`quote_handoff.py` 默认核对 `quote-search-policy/223`。复验旧报告须用 `--policy` 明确指定对应版本，支持 `quote-search-policy/207` 至 `quote-search-policy/223`，其中 `/219` 保留为历史报告兼容版本。同一交接中的单池、双跳、拆单及共享池报价须使用同一策略。`/223` 另外核对补充搜索限额、计数和预算原因，并在固定指纹计算前剔除补充限额。

前两阶段使用 `--quote-only`，采集和复验都必须显式选择。使用下文同一套输入和新的 `supplement` 目录，将共享池采集和交接两条命令分别替换为以下命令。保留下文的二进制摘要生成和前后核对步骤。

```sh
XONE_VERIFIED_BURST=1 python3.11 "$tools/ordered_split_http.py" --shared-geth-refresh dag --quote-only \
  "$harness" "$supplement/shared-bank.json" "$supplement/dag" "$geth"
# 核对二进制并按下文写入 router.sha256、harness.sha256 后执行
python3.11 "$tools/quote_handoff.py" --quote-only --grid-dir "$grid" --supplement-dir "$supplement" \
  --evm-reports "$XONE_GRID_REPORTS" --catalog "$catalog" --bank-directory "$bank_directory" \
  --router "$router" --harness "$harness" --output "$supplement/handoff.json"
```

仅报价模式复核 FAST 和 VERIFIED 报价、候选费用、共享池逐步金额、本地节点模拟、缓存和重组失效。每个方向在 `unified-verification.json` 记录请求路径。报告标记 `quote_only=true`、`shared_build_verified=false`。该归档不能用于要求构造证据的默认验收。交接中的 `/219` 固定单池还要求 12 格 Solana 受控账户收付复验，核对原始请求、计划、槽、池金库和账户余额变化。三个独立槽的本地对照不能证明主网同节点 Bank。

`/218` 在 `sharedV2BranchTripleSeed` 中增加 `maxExactOutAtoms` 和 `maxExactOutEstimates`。三分支 ExactOut 的分配目标合计最多 512 原子，最多估算 130,305 种分配。共享后缀的目标是公共段所需的中间币输入。ExactIn 上限和正式复核预算保持不变。

`/219` 在策略哈希中绑定每个路径前缀按物理池计数的规则和跨快照仿真预算范围。交接时核对 `multiAssetPoolSlotPolicy` 和 `candidateSimulationBudgetScope`。同一请求重算时，前一视图的仿真次数仍占用额度，前一视图的报价不能替代当前视图的复算。

`/217` 沿用 `/216` 的路由策略，并用 `sharedV2BranchTripleSeed` 绑定共享前缀或后缀的三分支预选上限。三个完整 Uniswap V2 分支的池互斥、各最多两跳、分配总量最多 128 个原子单位时，最多估算 8,001 种正整数分配。原有预算允许时，最多追加一项正式复核。旧版本不得携带该字段。

从仓库根目录运行。使用同一源码构建的 Router 和报价测试。将前述八链固定网格的两个 EVM 文件、Solana 的 `bound/`、Ethereum 的 `fixed_eth_multihop_grid.json` 和 Base 常规档 `base-grid.json` 放在 `$grid` 下，沿用 `XONE_GRID_REPORTS`、`XONE_BASE_PRESTATE`、`catalog`、`bank_directory` 和 `RUST_MIN_STACK`。用 `(cd integration/tools/reference/singleton-advanced/receipt-node && go build -o "$grid/receipt-node" .)` 构建本地 Geth 测试节点，设置 `geth="$grid/receipt-node"`。这里的 `grid` 使用绝对路径。以下流程使用受控节点，勿传入已有节点数据目录。

```sh
(
  set -e
  tools="$PWD/integration/tools/acceptance"
  router="$PWD/dex-router/target/debug/dex-router"
  harness="$PWD/dex-router/target/debug/examples/evm_dynamic_fee_harness"
  (cd dex-router && cargo build --locked -p xone-quote-api --example evm_dynamic_fee_harness)
  supplement=$(mktemp -d "$PWD/integration/artifacts/local/handoff.XXXXXXXX")
  export XONE_BASE_LIMITED_GRID_OUTPUT="$supplement/limited.json"
  (cd dex-router && cargo test --locked -p xone-quote-api --test mixed_pair_v3_exact_out \
    archived_base_bidirectional_limited_grid -- --ignored --exact)
  node integration/tools/ci/ordered-v2-split-replay.cjs "$supplement/shared-bank.json" --compare-dag
  before=$(shasum -a 256 "$router" | cut -d' ' -f1)
  driver=$(shasum -a 256 "$harness" | cut -d' ' -f1)
  XONE_VERIFIED_BURST=1 python3.11 "$tools/ordered_split_http.py" --shared-geth-refresh dag \
    "$harness" "$supplement/shared-bank.json" "$supplement/dag" "$geth"
  test "$before" = "$(shasum -a 256 "$router" | cut -d' ' -f1)"
  test "$driver" = "$(shasum -a 256 "$harness" | cut -d' ' -f1)"
  echo "$before" > "$supplement/router.sha256"
  echo "$driver" > "$supplement/harness.sha256"
  python3.11 "$tools/quote_handoff.py" --grid-dir "$grid" --supplement-dir "$supplement" \
    --evm-reports "$XONE_GRID_REPORTS" --catalog "$catalog" --bank-directory "$bank_directory" \
    --router "$router" --harness "$harness" --output "$supplement/handoff.json"
)
```

为 `fixed_quote_matrix.py` 或 `quote_handoff.py` 增加 `--process-grid "$out/process-plans.json" --process-reports "$XONE_GRID_PROCESS_REPORTS"` 可同时核对正常解析进程。使用补件时还须提供同一份 `--factory-supplement "$out/verified/supplement.json"`。查看 `evm_process` 区分未检查、部分覆盖和完整覆盖。加 `--require-evm-process` 后，缺少完整进程证明时即使 64 格固定金额全部匹配也返回非零。

共享池复验同时读取 `verified-legacy.json` 和 `verified-cached.json`，按归档区块时间、报价年龄和截止时间核对旧接口与统一接口返回的报价。除 `stateAgeMs` 外，两份响应必须与首次 VERIFIED 报价一致。启用 `XONE_VERIFIED_BURST=1` 时，保留 `verified-burst.json` 中的四份响应及 `unified-verification.json` 中的 `verifiedBurst` 记录。复验核对请求端点、响应摘要、耗时和四个请求的共同时间窗口。未采集并发样本的归档应同时省略这两项。

`evm_process.http_quotes` 统计已核验的正常进程 HTTP 报价。`strict_http_quotes` 只统计四种报价齐全的池。14 个池最多 56 份报价，两个 Ethereum V2 池属于同一协议组合，按链、协议、方向、模式去重后共 52 格。正常进程报价与固定网格是同一组请求的两种复验方式，不能相加计算交接总数。

如需单独核对 BSC Pancake V2 在高度 139490144 的四向报价，可在上述 `fixed_quote_matrix.py` 的部分进程复验命令后附加以下参数。`recent` 指向使用本轮同一份 Go 解析器和 Router 二进制重新执行 `bsc_recent_follow.py` 的输出目录，`prior` 指向原始单块双源记录目录。

```bash
  --bsc-report "$recent/report.json" \
  --bsc-baseline-report "$prior/second/report.json" \
  --bsc-replay "$prior/quotes.json" \
  --bsc-expected-sha256 d3f3e51dc8a7c1d5b531de733f13d3b09041b0c35d1907881a2aa8c414b67998 \
  --bsc-archive "$prior/source.json.gz"
```

仅当原固定进程唯一缺项为高度 136159243 的 Pancake V2 时适用。`cross_height_evm_process` 单独统计其他组合的 48 格和新高度的 4 格，核对双源原合约报价、快照和重启前后金额。新高度无法证明旧块状态，原 `evm_process` 和 `--require-evm-process` 判定保持不变。

报告只覆盖离线固定样本。Solana 仍使用三个不同槽位，Base 沿用前述代币模型、回调和缺失费用累计槽限制。共享池在本地 Geth 上核对计划、执行、费用和预算。采集前后的 Router 摘要可与 Solana 归档对照，Rust 测试生成的 EVM 样本按策略与原件逐笔核对。该结果不授予生产准入，未签名或广播主网交易。

### 同一 Router 的 EVM 和 Solana 联合报价

在仓库根目录执行，沿用上文的共享池 Node 依赖和 Solana SBF 运行时、程序及固定账户样本。使用默认 Cargo 输出目录。每次运行需指定新的结果目录。

```sh
set -e
export RUST_MIN_STACK=17477216
out=$(mktemp -d "$PWD/integration/artifacts/local/joint.XXXXXX")
(cd integration/tools/reference/singleton-advanced/receipt-node && go build -o "$out/receipt-node" .)
node integration/tools/ci/ordered-v2-split-replay.cjs "$out/dag.json" --compare-dag
(cd dex-router && cargo +1.90.0 build --locked -p xone-quote-api --example evm_dynamic_fee_harness &&
  cargo +1.90.0 test --locked -p xone-quote-api --test solana_native_economics \
    --no-run --message-format=json >"$out/build.jsonl")
provider=$(python3.11 -c '
import json, sys
[path] = [a["executable"] for line in sys.stdin if (a := json.loads(line)).get("executable")
          and a["target"]["name"] == "solana_native_economics"]
print(path)' <"$out/build.jsonl")
python3.11 -B integration/tools/acceptance/joint_verified_quotes.py \
  --harness "$PWD/dex-router/target/debug/examples/evm_dynamic_fee_harness" \
  --node "$out/receipt-node" --bank "$out/dag.json" --provider "$provider" --output "$out/results"
```

ExactIn 和 ExactOut 分别启动一个 Router，每个进程都加载本地 Geth 与受控 Solana Bank。每轮同时向两条链发送请求，先取首次 VERIFIED，再重复相同请求，最后取 FAST。EVM 重复报价仅允许状态年龄变化，Solana 按当前 Bank 重新仿真。检查 `results/report.json` 的通过标记及两个方向目录中的报价、证据和逐链指标。客户端 HTTP 请求时间重叠只能证明请求同时在途。该小样本不用于认定主网验收或生产延迟达标。

每波的 `evm_selected_dag` 记录最终共享路径的候选和绑定摘要、调用数据摘要、字节数、零字节数、gas 与费用。工具从报价的最终步骤和当次 Geth Bank 的池状态重建五步调用，核对费用证据中的绑定，再按样本价格换算。首次 VERIFIED 还要匹配节点仿真的绑定和 gas。跨轮比较时，截止秒数会改变编码中的零字节数及相应费用。

用同一份优化构建和不同输出目录分别运行 `--evm-concurrency 1`（默认）与 `--evm-concurrency 2`。`cases[].evm_concurrency` 记录 Router 实际配置。每波 `evm_dag_pair` 记录两个等毛额候选的费用、目标和选中状态，并核对普通及共享仿真合计不超过 16 次。并发配置本身不能证明两个仿真进程在时间上重叠。

ExactOut 的 `evm_ordered_grid` 使用本次 Geth 区块的池余额独立复算两条单路及等分拆单的两种执行顺序。固定样本中，普通最优拆单计费后的输入仍严格低于其余三格的零费用输入。VERIFIED 要求四格均有费用证据。FAST 允许旧版计费三格或优化后计费两格，并按格标注 `priced`。对照时确认 `zero_fee_dominated` 从 1 变为 2，保留较优单路和最优拆单的实际费用，且两条共享候选仍各有独立仿真。四格结论仅覆盖本样本的有序网格。

每个方向在三波请求后依次保留 `metrics-cold.txt`、`metrics-repeat.txt` 和 `metrics.txt`。报告中每波的 `rpc_delta.by_chain` 记录本波调用结果、账户和存储槽请求数量及累计微秒数。工具按模式核对分链与全局总数，检查调用结果计数守恒，并要求首次 VERIFIED 有实际账户读取。重复报价或 FAST 是否查询由实测结果确定。

对照独立 EVM 仿真程序时，先在 `dex-router` 目录执行 `cargo +1.90.0 build --locked -p xone-simulation --bin xone-evm-worker`，将生成的 `target/debug/xone-evm-worker` 复制到上述 harness 所在目录。给联合报价命令追加 `--worker-sha256` 和构建产物的 SHA-256 小写十六进制摘要，并指定新输出目录。工具核对文件、候选、选中执行、费用与验证证据中的程序身份。对比耗时应使用优化构建，将示例中 harness 和独立程序均用 `--release` 构建，路径中相应的 `debug` 改为 `release`。

### 固定快照报价与执行计划回放

从仓库根目录运行。需要本地 Rust 依赖缓存和 Python 3。第一次运行生成新样本，第二次直接用编译好的工具复核同一批输入。

```sh
out=$(mktemp -d "$PWD/integration/artifacts/local/projectors.XXXXXX") &&
RUST_MIN_STACK=16777216 python3 integration/tools/acceptance/projector_replay.py --out "$out/captures" &&
python3 integration/tools/acceptance/projector_replay.py --replay "$out/captures" \
  --bin-dir dex-router/target/debug/examples
```

这组工具只处理固定协议范围的 FAST 指示性报价。回放按捕获时的快照、请求和执行计划复算金额与报价编号。重建的旧格式用例只检验兼容性，不能充当历史采集证据。模型回放通过也不代表已在原合约或原程序执行。

### Balancer ExactOut 网格外报价回放

从仓库根目录运行。需要已有的 `integration/.runtime/stable-reference`（含 solc07、ethers、Ganache）和 `weighted-reference` 参考源码。使用空目录保存本次 HTTP 报价，保留原始固定网格不变。

```sh
out=$(mktemp -d "$PWD/integration/artifacts/local/balancer-grid.XXXXXX") &&
mkdir "$out/quotes" &&
(cd dex-router && XONE_BALANCER_GRID_DIR="$out/quotes" RUST_MIN_STACK=16777216 \
  cargo test --locked -p xone-quote-api --test stable_exact_out --test weighted_exact_out \
  --test managed_snapshot_exact_out --test composable_exact_out -- grid) &&
node integration/tools/acceptance/balancer_grid_replay.cjs "$out/quotes" "$out/report.json"
```

先用原始五档拆分的金额与后置余额检查参考数据。再按实际中选的每条路径调用固定版本的 Solidity StableMath 或池 `onSwap`，核对目标输出、所需输入和池余额。网格外拆分必须严格节省输入。报告中的 `saved` 是相对原网格最优值节省的卖出币原子单位，不含链上执行费。该回放不检查完整 Vault 结算或 ERC20 转账。

### 大额有序拆单合约回放

从仓库根目录运行。需要上述 `stable-reference` 的 ethers、Ganache，以及 `integration/.runtime/singleton-reference/node_modules` 中的 solc 0.8.26，依赖锁见 `integration/tools/reference/singleton-cl`。使用新的输出路径，避免覆盖旧证据。

```sh
export RUST_MIN_STACK=16777216
out=$(mktemp -d "$PWD/integration/artifacts/local/ordered-grid.XXXXXX") &&
(cd dex-router && cargo test --locked -p xone-quote-api --test launch_grid --no-run --message-format=json-render-diagnostics) > "$out/build.jsonl" &&
XONE_GRID_BIN=$(python3.11 - "$out/build.jsonl" <<'PY'
import json, sys
binary, = [r["executable"] for r in map(json.loads, open(sys.argv[1]))
           if r.get("executable") and r["target"]["name"] == "launch_grid"]
print(binary)
PY
) &&
XONE_GRID_BIN="$XONE_GRID_BIN" node integration/tools/ci/ordered-v2-split-replay.cjs "$out/ordered.json" --ordered-large-grid
```

在本地 Ganache 部署固定版本的 Uniswap V2 工厂、Router02、四个池及 `OrderedV2Split`。两个方向分别指定卖出和买入 1000 个 18 位代币，使用同一初始状态。测试通过 HTTP 获取报价，从缓存的兑换计划生成调用数据，核对两条路径的执行顺序、每跳金额、余额变化和成交限额。结果仅覆盖标准 ERC20 的本地有序执行，未向公共网络广播。

`ordered.json.binding.json` 记录部署与初始池状态，`ordered.json.grid.json` 记录实际经济策略、四份报价、计划与交易数据。`ordered.json` 保存交易哈希、逐跳事件、余额和失败回滚结果。每组同时对照两个单路和六个有序四等分方案，比较代币原子数量，Gas 另列。

### 同快照执行费用与净额对照

沿用上节生成的 `XONE_GRID_BIN` 和输出目录。需使用包含 `ordered_fee_grid` 的新构建，脚本拒绝覆盖同名文件。

```sh
XONE_GRID_BIN="$XONE_GRID_BIN" node integration/tools/ci/ordered-v2-split-replay.cjs "$out/fees.json" --ordered-fee-grid
```

Rust 优化器每评估一个完整方案就提交绑定的交易数据，本地 Ganache 在同一父块执行。单路直接调用 Router02，拆单调用 OrderedV2Split。完全相同的交易复用收据。Gas 单价固定为 1 gwei，原币费用由收据和付款人余额变化交叉验证。授权已提前完成，本次只计兑换交易。

分别使用每 wei 折算 1 或 1000000 个计价币原子单位的合成测试值，以及无估值场景。ExactIn 最大化收到的代币减费用，ExactOut 最小化实际支付加费用。无估值时按原始收付比较，保留原币费用，净额为空。此模式直接验证优化器回调，不代表 HTTP 已接入市场价格。

`fees.json.binding.json` 保存部署信息，`fees.json.grid.json` 保存快照、策略及每组排名，`fees.json` 保存候选、实测收据和单路对照。

## 逐链状态年龄上限

三个服务的配置文件都支持在 `chains` 的单条链上填写 `max_state_age_ms`。单位为毫秒，取值为 1 到 315360000000 的整数。省略时沿用全局值，显式填写 `null` 或 0 会导致配置校验失败。

解析器和 Router 恢复基线时取逐链上限与 `startup.max_baseline_age_ms` 中的较小值。Router 判定报价状态是否可用时取逐链上限与 `routing.max_state_age_ms` 中的较小值。例如全局基线为 120000、报价为 30000，某链设置 10000，则这条链在两处都以 10000 为上限，其他链不受影响。若需从发布到报价都执行同一限制，在对应解析器和 Router 的配置中分别设置。选择阈值时需考虑该链确认层级的实际延迟。

## 构建与测试

在 `xone` 目录执行：

```bash
# 委托 chain-parser-go、chain-parser-rust、dex-router 各自的 make build
make -C integration build

# 公共副本/边界检查及三个服务自己的契约测试
make -C integration contract-test

# 运行各服务的 make check，并记录退出码和日志
make -C integration check

# 公开主网 RPC 联调，读取八条链的真实池状态
make -C integration public-rpc-test

# 要求八条链都通过正式解析器启动并发布池快照
make -C integration public-rpc-owner-test
make -C integration public-evm-replay-test
make -C integration public-evm-window-test
make -C integration public-bsc-swap-test
make -C integration public-solana-replay-test

# 构建后执行隔离三进程离线联调；自动停止本次子进程
make -C integration fixture-test

# 默认本地测试：check、fixture-test、日志字段校验和报告
make -C integration test
```

`make -C integration` 默认执行 `test`。`acceptance-report` 与 `test` 使用相同的现有离线验收流程。报告写入 `integration/artifacts/local/`。未通过的代码检查或联调会返回失败，不会标记为成功。

Raydium CLMM 的参考数据按 Static、Token Fee、Bitmap、Seed、Dynamic 顺序刷新。Seed 和 Dynamic 的刷新入口分别重跑原程序测试，核对样本与生成报告的摘要，然后写入本地原程序复验报告，用于对应的 `*-audit-test`。五种范围均已生成样本后，`make -C integration rayclmm-all-differential-test` 共用一轮三服务检查并分别写出差分报告。 [原程序参考数据](tools/reference/raydium-clmm/README.md)

主网测试使用各解析器的 `config-dev.yaml`，每次启动分配临时本地 API 端口、凭据和空状态目录。Ethereum 使用 MEV Blocker 与 PublicNode，Solana 使用官方 RPC 与 Pocket Network。两条链均通过正式解析器发布池快照，再按同高度或 slot 核对块哈希、父哈希和时间。Solana 同时检查 Raydium 账户批次的 slot 与块引用一致，并按金库余额扣除累计费用复算两侧净储备。Ethereum 还在该高度复查 DAI/WETH 池的运行时代码、工厂、代币和两侧储备。另六条 EVM 链使用 [主网目标配置](config/chain-targets.json) 中的池地址、工厂、代币和合约代码 SHA-256 读取固定 finalized 高度的状态。BNB Smart Chain 核对 Pancake V2 双边储备，Base、Arbitrum One、OP Mainnet、Polygon PoS 和 Avalanche C-Chain 核对 Uniswap V3 价格、tick 和流动性。读取后再次核对块头。

`public-rpc-owner-test` 为这六条链逐一启动 Go 解析器，使用目录中的前两个 RPC 核验原生区块和回执。V3 读取当前 bitmap word 的全部初始化 tick，主网复验配置使用最多四个并行请求、每个批次最多 16 个 tick。Base 公开端点有批次大小和调用频率限制，验收配置对该链逐条读取。解析器快照须与同高度合约状态匹配。单链复验可在构建后运行 `python3 -B integration/tools/acceptance/public_rpc_smoke.py --all-owners --chain arbitrum`。同一进程的多链复验使用 `--shared-owner --chain base --chain optimism`。这两条链上的 WETH 合约地址相同，池、区块和价格仍需按各自 chain key 校验。每条链打印实际回读端点。Go 采用开发配置的 20 分钟时效限制，Solana 为 2 分钟。公网来源过期、核对不一致或服务启动失败均会返回非零。主网联调均只读，结束时清除本次临时凭据、状态和日志。

`public-evm-replay-test` 从七条 EVM 主网逐链采集正式解析器使用的原始 RPC 响应，按端点封存请求和响应，包含完整的 JSON-RPC 批次。随后用本地回放端点和空状态目录重启解析器，检查每个来源均参与，所需请求均有记录，并比较完整发布快照。输出包含快照 SHA-256、各来源回放请求数以及归档和实际重放的批次数。构建后可用 `python3 -B integration/tools/acceptance/public_rpc_smoke.py --evm-replay --chain arbitrum` 单链复验。

七链共享进程可运行 `python3 -B integration/tools/acceptance/public_rpc_smoke.py --go-binary "$PARSER" --evm-replay --shared-owner`。各链首次可读时并行核对同高度状态，在同一临时卷用硬链接保留当时可见的全部已封存原件，待解析器退出后再严格回放。若启动重试时同一来源给相同请求返回不同结果，包括移动的 finalized 标签，本次回放失败。

七链固定高度 V3 故障测试需要已生成的七个 V3 报告及其引用的原件。`REPORTS` 为包含各部署子目录的报告目录，其上一级须有 `fixed_evm_capability_grid.json` 和 `matrix.json.evidence/v3.json`。仅当后者不存在时，改读 `final-matrix.json.evidence/v3.json`，仍核对网格摘要和 VM 证据。以下命令使用本机构建的 Go 解析器和 Router，输出目录必须尚不存在。

```sh
python3 -B integration/tools/acceptance/shared_evm_replay.py \
  --go-parser "$PARSER" --router "$ROUTER" --reports "$REPORTS" \
  --fault-chain evm:8453 --out "$OUT"
```

可将故障链换为七条 EVM 链中的任一条。默认使用单端点，检查初始双向 ExactIn、ExactOut，断联和单来源恢复期间其余六链的报价，以及新状态目录冷启动后的七链报价。故障链缺少第二端点确认时须拒绝服务。

增加 `--recover-in-place` 并指定新的输出目录，可让故障链使用两个本地端点。双端断联须记录 `RPC_IDENTITY_NO_HEALTHY_PROVIDER`。只恢复主端点后，次端点身份检查须失败，解析器须记录 `FORK_INDEPENDENT_PROVIDER_REQUIRED`。这两个阶段都检查故障链四种报价返回 503。双端恢复时，检查原进程和状态目录、两端身份及固定高度区块头请求、撤销和重新提交后的引用，以及四种报价与 VM 证据的一致性。最后再验证冷启动。`report.json` 中的 `recovery.phases` 记录各阶段进程与端点证据。两个端点共用一份固定高度归档，其他六链按阶段抽检。该结果无法证明提供商独立、跨节点切换或主网同窗通过。

同时增加 `--recover-in-place --rebuild-replica` 可验收两个 Router 进程独立读取同一 Go 解析器的七链基线。故障链断联后两台均须拒绝旧报价，随后停止第二台。原进程双端恢复后，从新空目录启动替代副本。测试中继暂缓交付解析器的基线响应，此时替代副本须拒绝故障链四种报价，健康副本须立即通过七链 28 种报价。放行后，两台各复验 28 种报价及七链快照引用。结果见 `report.json` 的 `replica`，独立日志见 `replica-original/` 和 `replica-rebuilt/`。这是同机 HTTP 开发日志测试，Kafka 消费与跨故障域切换须另验。

八链联验在上述单 Router 命令中增加 `--recover-in-place --solana-parser "$RUST_PARSER" --solana-case cpmm`，可将 `cpmm` 换为 `clmm` 或 `orca`，每次使用新输出目录。需准备 2026-11-28 的 Solana 回采目录和原生复算依赖，具体路径见 [shared_solana_case.py](tools/acceptance/shared_solana_case.py)。Router 同时读取 Go 和 Rust 两个解析器的日志。初始、双端断联、单端恢复、双端恢复及冷启动各阶段，都要求八条链的客户端报价请求有共同在途时间，见 `report.json` 的 `joint.windows`。复算耗时单列。联合模式使用 1500 毫秒报价超时和 5000 毫秒有效期。历史状态允许离线回放，不能据此判定主网新鲜度或持续负载下的性能。

八链联验可再加 `--rebuild-replica`。原副本与健康副本分别核对初始和断联状态，随后停止原副本。双端恢复后，在空目录重建副本，分别暂缓交付 Go 和 Rust 的基线。重建副本必须在收到基线前拒绝故障 EVM 链和 Solana 的双向 ExactIn、ExactOut，健康副本同期须能服务八链。放行后，两个副本的快照引用须与各解析器一致。Solana 报价缓存按 Router 地址和进程号分别核对。报告 `joint.windows` 额外记录 `replica.initial`、`replica.offline`、`replica.healthy_during`、`replica.rebuilt` 和 `replica.healthy_after`。可用 `replica.hold_started_ns` 和 `replica.hold_ns` 复核拒绝请求及健康副本报价是否位于同一暂停交付时段。 `replica.delivery` 中八条链的 `held_ns` 须全部早于暂停期抽检，`release_ns` 之后逐链记录 `first_written_ns`，最后记录 `stopping_ns`。首次交付失败或停机前连接中断均导致验收失败。仅已成功写入且开始停机后取消的重复拉取可列入 `cancelled_polls`。

在上述八链双副本命令中增加 `--replica-load-waves 3` 会在暂停交付期间连续执行三批，包含原有第一批。每批有 28 份 EVM 报价、4 份 Solana 估算和 4 份 Solana 绑定报价。后续批次仅改变 EVM 收款地址，保留原金额和验证依据。Solana 的付款和收款地址固定。每批须有八链请求同时在途，整个检查仍受原 15 秒上限约束。按机器速度及原生复算耗时选择批数。

用 `python3.11 -B integration/tools/acceptance/shared_replay_latency.py "$OUT"` 检查本次 `--out` 指定的目录。工具按阶段核对健康主副本的服务端日志和请求标识，分别报告全程、暂停期间和每批的 P50、P95、P99 及重复请求和报价 ID 数量。全程及暂停期间的成功报价均要求 P95 ≤ 200 毫秒、P99 ≤ 500 毫秒。故障拒绝单列。统计包含缓存复用，重复请求数无法直接换算为命中率。这项验收限定在同机固定历史回放。

### 八链并发报价与两条链连续更新

使用上面的七链原件和 Solana 目录，另提供已验收的 [BSC 三块窗口](#bsc-pancake-v2-已终局单池对照)、Base 活跃窗口目录及三字附录。每次使用新输出目录。日志默认 INFO，增加 `--debug` 可对 Go 解析器与 Router 启用 DEBUG。

```sh
python3.11 -B integration/tools/acceptance/shared_update_resources.py --record "$OUT-samples.jsonl" -- \
  python3.11 -B integration/tools/acceptance/shared_update_replay.py \
  --go-parser "$PARSER" --router "$ROUTER" --reports "$REPORTS" \
  --solana-parser "$RUST_PARSER" --solana-case cpmm --out "$OUT" \
  --bsc-archive "$BSC_SOURCE" --bsc-sha256 "$BSC_SHA256" \
  --base-directory "$BASE_DIR" --word-archive "$WORDS" --word-sha256 "$WORD_SHA256"

python3.11 -B integration/tools/acceptance/shared_update_latency.py "$OUT" --output "$OUT/latency.json"
python3.11 -B integration/tools/acceptance/shared_update_resources.py "$OUT" \
  --samples "$OUT-samples.jsonl" --output "$OUT/resources.json"
```

依次选择 `cpmm`、`clmm` 和 `orca`。两个 Router 初始均须通过八链报价。停止一个副本后，同时推进 BSC Pancake V2 和 Base Slipstream 的历史区块两次，再用空目录重建副本。每批八链请求必须同时在途。允许同批请求分属更新前后的两个视图，每笔按其快照核对金额，已切到新引用后不得回退。其余五条 EVM 链和 Solana 使用固定状态。

给回放命令加 `--rebuild-load` 后，存活副本在空目录副本启动期间持续接收完整八链请求，直到轮询确认新副本八条链的状态均就绪并与对应解析器基线一致。随后再次核对两个副本。延迟报告的 `recovery.rebuild_start_to_ready_ns` 包含进程启动、HTTP 检查及轮询间隔。`recovery.common_waves` 至少为 1，要求一批八条链同时在途的公共时间段与重建窗口严格重叠。`recovery.actual_overlap` 只计入实际重叠的请求，按服务端日志计算各链延迟。此窗口无法区分内部构图时间和等待轮询的时间。

在 POSIX 环境给采集命令同时加 `--crash-during-update --rebuild-load --distinct-requests`，可在第一轮推进的第二批请求期间向本次启动的 `original` Router 子进程发送 SIGKILL。该模式与 `--owner-pause` 互斥。两个副本先完成初始报价对照，后续请求直接发往存活的 `primary`。这项检查不涵盖负载均衡器重新分流或被终止副本上请求的重试。

```sh
python3.11 -B integration/tools/acceptance/shared_update_latency.py "$OUT" \
  --require-crash-during-update --require-eight-chain-overlap --require-common-kind EXACT_IN \
  --require-stage-timings --output "$OUT/latency.json"
```

若采集时使用 `--exact-out-first`，将上面的 `EXACT_IN` 换成 `EXACT_OUT`。离线审计检查进程身份、退出码与信号时间，要求发出信号时至少一笔存活副本的请求在途，并在下一批开始前确认退出。`recovery.crash.in_flight_request_ids` 对应信号时刻的客户端请求，`after_stop` 仅统计确认退出后新发、在首轮消费完成前有八链交集的请求。第二轮更新和空目录重建也须有八链交集。资源采样将第一轮分为信号前、等待退出、退出后三段，短窗口没有样本时不估算 CPU。

要逐次确认八条链同时有 HTTP 请求在途，给 `shared_update_latency.py` 添加 `--require-eight-chain-overlap`。两次区块推进分别从发起推进到观测到消费完成计时，启用 `--rebuild-load` 时另检查副本重建窗口。`eight_chain_overlap` 保留每段交集的起止时间及请求 ID。同一请求跨越多个交集时，在该窗口的统计中只计一次。分位数取自匹配的服务端 FAST 日志，客户端区间相交不能证明服务端同时在执行八次计算。

同一组输入分两个新目录运行。第一组按默认顺序采集，离线检查加 `--require-common-kind EXACT_IN`。第二组给回放命令加 `--exact-out-first`，离线检查加 `--require-common-kind EXACT_OUT`。两组都保留双向 ExactIn、ExactOut 及金额校验。检查 `eight_chain_overlap.common_kind`，每个窗口都须有八链同种请求的正时长交集。

若要求八条链同时有带地址的报价在途，采集时加 `--sync-bound-start`，上面的离线审计命令加 `--require-bound-overlap`。采集时先完成 Solana 本批首个免地址估算，再让它的首个有地址请求和七条 EVM 链一起出发。估算仍参与完整批次的金额、时序及日志检查。该启动方式不能与 `--owner-pause` 合用。

离线检查也接受旧报告。它从匹配的 Router 日志中排除估算，按实际 HTTP 时间重新计算 `eight_chain_overlap.bound`。与 `--require-common-kind` 合用时，另查 `bound.common_kind` 中的两个推进窗口及采集到的重建窗口。强制终止原副本时，还要求 `after_stop` 中有八链同种有地址请求的交集，所有请求均须在确认退出后发起。任一所需窗口缺少正时长交集即失败。

若要验证服务端计算区间，采集端同时加 `--sync-bound-start --sync-worker-start --distinct-requests`。每批先在本机为每条链建立首个有地址请求的连接，所有请求准备完成后，在同一个线程依次发送完整请求。Base 先发，BSC 最后发。每个请求独立记录发送和收完响应的时间。其余报价沿用原采集流程。此模式用于测试集中到达的请求，不包含首笔 TCP 建连耗时。

审计时加 `--require-worker-overlap`，同时启用有地址报价和分阶段计时检查。仅比较存活的 `primary` 进程内单次计算的起止时间，要求与日志中的计算耗时一致。每个请求的计算区间都必须落在客户端收发区间内，扣除已知的计量前后耗时后，取所有请求允许的时钟偏移交集。只统计在所有可能偏移下均落入指定窗口的时间段。使用 `--require-common-kind` 时检查 `eight_chain_overlap.worker.common_kind`。旧日志缺少计算区间时不能通过。该方法仅适用于同机单调时钟，不能用于跨主机对时或证明 CPU 同步执行。

要单独测量每笔都经过搜索、数学计算和分配的 FAST 请求，在采集端加 `--distinct-requests`，离线运行 `shared_update_latency.py` 时加 `--require-distinct-requests`。可以与上述同种请求交集检查和重建负载一起使用。七条 EVM 链按批次更换本地收款人，Solana 按批次调整 `slippageBps`，保持原币对、指定数量和原生参考账户不变。只用于本地报价，不提交交易。

复验按副本核对请求摘要和报价编号是否重复，逐条检查 Router 日志中搜索、数学计算及分配的耗时。旧报告仍可用原命令复验。独立请求不代表池数据、索引或底层存储缓存为空，HTTP 在途交集也不能证明八条链在同一时刻都占用 CPU。

离线命令 `shared_update_latency.py` 加 `--require-stage-timings` 时同时要求独立请求。仅对具名、单次尝试的 FAST 报价核对 HTTP 前后耗时、处理器耗时和总时长，以及各阶段的包含关系。在 `stage_timings.per_chain` 中按链和方向查看分位数和最慢请求。未归属时间按每个请求分别计算后再统计分位数。无地址估算沿用原金额和计算检查。

`quality` 逐条核对带地址报价。Base 和 BSC 按每条响应对应的快照重算，核对请求、计划和执行绑定。其余五条 EVM 链和 Solana 与保留的参考金额比对，离线审计不会重新启动原合约或原程序。Solana 估算另计入延迟统计。

`--record` 在本机用 `ps` 采集本次运行的解析器与 Router 子进程，默认每次采样后等待约 250 毫秒。短时副本可在命令分隔符 `--` 之前加 `--interval-ms 50`，允许 10–1000 毫秒。实际采样间隔还包括执行 `ps` 的耗时。`resources.json` 按进程和阶段列出 RSS、可观测的 CPU 累计增量及日志字节数。短于采样间隔的阶段可能没有完整样本，不能把空值当作零消耗。报告中的最大 RSS 只代表采样期间的观测值。

`during` 统计整个更新阶段的批次。`actual_overlap` 按各次 HTTP 请求的起止时间筛选与区块推进到消费完成之间有交集的请求，用匹配的服务端日志计算延迟。Solana 估算与绑定报价分别计数。重复请求和缓存复用保留在统计中。此用例使用本机 HTTP 开发日志，不能替代主网同窗、Kafka、独立故障域或生产容量验收。

`state_age_ms` 按逐条报价日志时间减对应区块时间统计。历史窗口的年龄包含归档至回放之间的时间，不能据此判断实时新鲜度。`actual_overlap.steps` 分别报告两次推进至主副本观察到消费完成的时长，按链核对有样本的重叠请求。`recovery.rebuild_start_to_wave_end_ns` 从开始重建计至重建副本完成首批请求，期间还包含主副本的一批恢复报价。

八链回放仅给临时 Router 设置每分钟 10,000 次请求的本地额度，报告记录 `router_requests_per_minute`。该配置也将八链时每链报价缓存容量从 125 提高到 1,250。触发限流时直接失败。Solana 固定 Bank 的四个原生参考在启动时计算，按同一案例和请求复用。各批仍通过 HTTP 获取并核对报价。`native_startup_elapsed_ns` 是启动时的参考计算耗时，不能按请求累加。

可为八链回放增加 `--quote-metrics`，在原副本、主副本和重建副本各自完成最后一批报价后采集指标。运行 `python3.11 -B integration/tools/acceptance/shared_update_quote_metrics.py "$OUT" --output "$OUT/quotes.json"`，按进程与链核对 FAST 请求、结果、两种方向的响应数，并用日志原始计时复算各个耗时桶与总和。此回放要求所有报价成功，限流、取消与 VERIFIED 另由 API 测试覆盖。

给 `shared_update_replay.py` 增加 `--rocksdb` 可同时核对 Solana 固定 Bank 使用的在线库。回放完成后运行 `python3.11 -B integration/tools/acceptance/shared_update_rocksdb.py "$OUT" --output "$OUT/rocksdb.json"`。初始、两次更新稳定后、重建后的采样都须来自同一 Rust 解析进程，指标可用且 WAL 已写入，累计计数不得回退。固定 Bank 允许计数不变，不能据此推断持续写入能力。该选项可与 `--pebble` 同时使用。 仅当该链的 RocksDB 指标只有一行 `metrics_available=0` 时，采集器才会间隔 20 毫秒重采，最多尝试三次。失败采样保存在 `unavailable_samples`，离线检查会核对进程、时间间隔和阶段。连续不可用、返回不完整或 HTTP 失败都会中止本次验收。

为上面的 `shared_update_replay.py` 增加 `--pebble`，可在初始、两次更新稳定后和重建后采集七条 EVM 链的在线状态库指标。普通构建保留 Pebble 默认参数。先运行以下第一条命令复核普通构建的报告。

```sh
python3.11 -B integration/tools/acceptance/shared_update_pebble.py "$OUT" --output "$OUT/pebble.json"

replay=$(mktemp -d)
mkdir "$replay/events"
(cd chain-parser-go && go build -trimpath -tags=xone_compaction_replay -o "$replay/chain-parser-go" ./cmd/chain-parser)
```

压缩对照使用新的 `OUT`，将 `PARSER` 指向 `"$replay/chain-parser-go"`，设置 `export XONE_COMPACTION_REPLAY_DIR="$replay/events"` 后重新运行带 `--pebble` 的八链回放。仅此测试构建对临时新库使用 64 KiB 内存表和 L0 压缩阈值 1。它保留正常的区块写入，在关闭时按链保存 Pebble 的压缩事件。随后运行以下命令。

```sh
python3.11 -B integration/tools/acceptance/shared_update_pebble.py "$OUT" \
  --events "$replay/events" --output "$OUT/pebble.json"
unset XONE_COMPACTION_REPLAY_DIR
```

`public-evm-window-test` 默认从 BNB Smart Chain 主网采集正常 Go owner 的启动快照和至少三个连续提交。验收检查同一 generation 内的父块、journal 序号和完整池状态，在第二个公开端点复核首末池状态。封存的 finalized 响应提供首末区块锚点。离线阶段用两个只读本地回放端点按编号解码，在空 Pebble 目录重建 journal，核对两份完整快照、每条记录的编号和状态摘要，以及包含交易事实的 staging 摘要。构建后可用 `python3 -B integration/tools/acceptance/public_evm_window.py --chain polygon --commits 3` 复验其他指定主网。结果记录区块与完整截面摘要，命令退出时清理本次归档和临时库。

### 八链回放中的 Solana 解析进程暂停与恢复

使用上一节相同的二进制与历史输入，为每次运行选择新的 `OUT`。该模式需要支持 `SIGSTOP` 和 `SIGCONT` 的本地环境，只暂停本次启动的 Rust 解析子进程。Go 解析器和两个 Router 继续运行。

```sh
python3.11 -B integration/tools/acceptance/shared_update_replay.py \
  --go-parser "$PARSER" --router "$ROUTER" --reports "$REPORTS" \
  --solana-parser "$RUST_PARSER" --solana-case cpmm --out "$OUT" \
  --bsc-archive "$BSC_SOURCE" --bsc-sha256 "$BSC_SHA256" \
  --base-directory "$BASE_DIR" --word-archive "$WORDS" --word-sha256 "$WORD_SHA256" \
  --owner-pause
python3.11 -B integration/tools/acceptance/shared_owner_pause_audit.py "$OUT"
```

依次使用 `cpmm`、`clmm` 和 `orca`，另加 `--exact-out-first` 复验另一种请求顺序。暂停模式自动使用独立请求，固定各链区块和池内容。请单独运行更新及重建模式，暂停模式不能与 `--rebuild-load`、`--quote-metrics`、`--pebble` 或 `--rocksdb` 组合。

默认允许恢复原代次，或在刷新超时后撤销旧范围并发布新代。加 `--pause-during-rpc` 会等到本地 `getMultipleAccounts` 请求到达再暂停解析器，要求实际发生撤权和重发。原始日志必须依次包含初始提交、撤权和新代提交，写入者和规范链纪元保持不变。审计逐副本核对快照和图版本，并用响应头 `x-request-id` 对照拒绝日志。

两副本先各自完成八链报价。系统确认解析子进程暂停后，在两副本仍报告 Solana 就绪期间先核对七条 EVM 链。等两个副本都报告 Solana 不可用后，再核对七链报价及 Solana 双向 ExactIn、ExactOut 的四次 `503 CHAIN_NOT_READY`。恢复同一进程后重新核对八链。报告保留进程号、时序、报价及日志摘要。该场景使用本机归档与 HTTP 开发日志，未模拟进程重启、主备接管或独立故障域。

<a id="bsc-parlia-finality"></a>

### BSC Parlia 签名最终性

在 BSC 主网 Go Parser 链配置启用 `parlia_finality` 时，`anchor_hash` 填入独立核对的 Fermi 时代 epoch 区块哈希，`proof_file` 指向从该区块开始的连续 RPC header NDJSON。用原子重命名替换文件，最多包含 4,096 个区块头。验证通过后，Parser 用签名最终化头的编号读状态，并检查基线和每次提交的完整区块引用。文件必须覆盖已持久化游标，最终化头必须满足 `startup.max_baseline_age_ms`。替换失败或证据回退会暂停该链发布。

在 `chain-parser-go` 下可用 `go run ./cmd/verify-parlia-window --headers "$proof_file" --anchor "$anchor_hash" --anchor-height "$anchor_height" --refresh-rpc "$rpc_url" --refresh-interval 5s` 从已核对的 epoch 开始续采。命令在替换文件前校验签名和既有最终化头，采集失败时保留上一次有效文件。省略 `--refresh-interval` 执行一次刷新。

可用 `go run ./cmd/verify-parlia-window --headers "$next_proof" --anchor "$next_anchor" --previous-headers "$previous_proof" --previous-anchor "$previous_anchor"` 独立核验两个签名窗口。在线换锚使用 `rotation_file` 指向窗口索引，链配置中的 `anchor_hash` 保持为最初独立核对的固定信任根。索引包含 1 至 8 个窗口，每项填写与索引同目录的证明文件名。前驱窗口提供其文件字节的 SHA-256，末窗可用同一续采命令原子刷新。

```json
{
  "version": 1,
  "windows": [
    {"anchor_hash": "<固定信任根>", "proof_file": "previous.ndjson", "sha256": "<64 位十六进制摘要>"},
    {"anchor_hash": "<新 epoch 锚哈希>", "proof_file": "current.ndjson"}
  ]
}
```

先准备全部证明文件，再原子替换索引。旧窗口必须已最终化新锚，新窗口必须覆盖旧签名最终化头和该 owner 已提交的区块引用。Parser 持久化新锚和水位后才使用新窗口。持久化之后，可将索引缩短到当前已接受的锚开头。停机太久而无法取得覆盖旧提交的新窗口时，该链继续等待可验证的证据。

同时启用 `journal.raw_evidence` 时，正常 BSC 基线和区块提交会在 canonical Unit 的 `snapshot.source` 中绑定 Parlia 签名窗口归档，保留证据包 SHA-256、固定信任根和 `archive_id`。轮换时，Parser 会先保存已验证的前驱窗口，再推进持久锚。若在曾经缩短索引后首次启用证据归档，需要先提供从固定信任根到当前已接受锚的完整窗口。单个证据包最多 16 个窗口、64 MiB，并受原始证据配置的单对象和总容量约束。

从 canonical journal 取得原始提交 Unit JSON，使用配置的内部鉴权访问 `GET /internal/chains/evm:56/parlia-evidence/{archive_id}` 保存原始响应字节。通过独立留存的信任锚和 canonical 提交 ID 验证该提交。

```sh
source-evidence --verify-parlia-owner owner-unit.json --parlia-evidence bundle.json \
  --parlia-anchor "$trusted_root" --expected-commit-id "$owner_commit_id"
```

启用原始证据归档和维护后，可以从正常 BSC Parser 采集一个当前已提交的样本。采集绑定同一序列的 canonical Unit、持久 owner 回执和签名归档。离线复验重新计算 Unit 摘要，以采集目录之外保存的信任根和 commit ID 逐窗验签。

```sh
python3.11 -B integration/tools/acceptance/r02_bsc_parlia_gap.py \
  --capture-owner "$bsc_owner_url" --owner-token-file "$bsc_owner_token_file" \
  --capture-directory /path/to/bsc-owner-capture --source-evidence-bin /path/to/source-evidence \
  --trust-anchor "$trusted_root"
python3.11 -B integration/tools/acceptance/r02_bsc_parlia_gap.py \
  --replay-owner-directory /path/to/bsc-owner-capture --source-evidence-bin /path/to/source-evidence \
  --trust-anchor "$trusted_root" --expected-commit-id "$owner_commit_id"
```

也可用公共主网源新启动一个正常 Parser，采集当前签名提交。脚本向独立来源核对 epoch 锚点和签名最终块，让 Parser 双源验证区块和回执，并在采集目录之外保存收到的 canonical commit ID 和信任根。输出父目录需预先存在。

```sh
python3.11 -B integration/tools/acceptance/r02_bsc_parlia_gap.py \
  --capture-public-owner --parser-bin /path/to/chain-parser-go --verifier-bin /path/to/verify-parlia-window \
  --source-evidence-bin /path/to/source-evidence --capture-directory /path/to/bsc-owner-capture \
  --owner-pin-file /path/to/bsc-owner-pin.json
```

独立复验可使用 `--replay-owner-directory` 及 `--owner-pin-file`。首两个公共端点供 Parser 获取完整区块和回执，第三个端点用于核对签名窗口。可用 `--rpc-urls` 替换端点。

指定 `--max-finalized-age-seconds` 可为本次公开窗口设置基线年龄上限。在线 owner、首末池状态复核和离线回放使用同一时限，报告的 `max_baseline_age_ms` 记录实际配置值。省略时使用开发配置的 20 分钟。

可用 `--max-tail-blocks` 和 `--block-stage-workers` 调整本次 owner 的追赶上限和并行 staging 数量。报告记录这两个配置值。在线和离线验收应使用同一次源码构建的 Go owner 与回放工具。

用 `--capture-directory` 指定一个新目录可留存原始响应、Pebble 和 `online-window.json`。在线首末池状态核对完成后，工具先写入快照和连续 journal，再执行离线回放。该目录在回放失败后仍可用于复验。

对已有采集目录使用 `--replay-directory` 可直接重新执行离线验收。指定与采集一致的 `--chain`，追赶和采集参数沿用留存配置。回放验证首末见证引用和完整 journal，在新临时目录通过两个本机端点读取原始归档。新采集在 `online-window.json` 的 `pool_witness_records` 保留首末池状态核对的 RPC 请求、原始响应及 SHA-256。离线按请求顺序重新解码并核对已发布池状态。旧归档继续核对已留存的池状态。

BNB Smart Chain 的 Pancake V3 连续窗口可选择固定的 USDT/USDC 池。首末状态复核池和工厂字节码、零 LM、费率、价格、流动性及当前 bitmap 字的所有初始化 tick。开启 Router 时，两家 RPC 的 QuoterV2 都必须在末块返回与 Router 一致的双向 ExactIn 和 ExactOut。`--quoter-rpc-urls` 可单独指定支持历史状态读取的两家报价见证。保留窗口后，离线复验使用同一 `--pool-protocol pancake-v3` 和两组已归档的 QuoterV2 观测。

此验收为常规 Go Parser 启用链级 `pancake_v3_journal`，要求 BSC 原生区块和回执承诺。`--require-swaps` 等待窗口内至少一个已准入池的 Swap，并将每个块的 journal 事实与独立 `eth_getLogs` 结果比较。留存窗口可在 `--replay-directory` 模式复用该参数。此前留存配置按原解码版本回放。

```sh
python3.11 -B integration/tools/acceptance/public_evm_window.py \
  --chain bsc --pool-protocol pancake-v3 --commits 32 --require-swaps --window-timeout 330 \
  --max-finalized-age-seconds 300 --max-tail-blocks 384 \
  --block-stage-workers 4 --poll-interval-ms 7000 \
  --rpc-urls https://bsc.nodereal.io https://bsc-rpc.publicnode.com \
  --quoter-rpc-urls https://bnb-mainnet.g.alchemy.com/public https://bsc-rpc.publicnode.com \
  --quote-binary dex-router/target/debug/dex-router
```

<a id="polygon-uniswap-v3"></a>

Ethereum、OP Mainnet、Polygon、Base 和 Arbitrum 的标准 Uniswap V3 池可用 `uniswap_v3_journal` 发布原生回执验证后的 Swap 事实。新范围使用 `uniswap-v2-v3-swaps/1`。验收脚本在选中这些链的 Uniswap V3 池时启用该范围，历史归档沿用留存配置。Avalanche 继续使用已结算区块的解码器。以下命令复验 Polygon 的连续 journal、独立 Swap 日志和双源报价。Polygon 的 tick 批读会验证固定 Multicall3 字节码及执行高度。

```sh
python3.11 -B integration/tools/acceptance/public_evm_window.py \
  --chain polygon --pool-protocol uniswap-v3 --commits 32 --require-swaps \
  --window-timeout 410 --max-finalized-age-seconds 2400 --max-tail-blocks 384 \
  --block-stage-workers 2 --poll-interval-ms 6000 \
  --rpc-urls https://rpc-mainnet.matic.quiknode.pro https://polygon-bor-rpc.publicnode.com \
  --quoter-rpc-urls https://polygon.gateway.tenderly.co https://polygon-bor-rpc.publicnode.com \
  --quote-binary dex-router/target/debug/dex-router
```

### Base Aerodrome V2 与 OP Mainnet Velodrome V2

在这两条链的 Go Parser 配置中，`op_stack_swap_journal` 为 `true` 时，原生区块及回执校验后的已准入 Aerodrome V2 或 Velodrome V2 池使用 `op-stack-v2-v3-swaps/1`。该版本保留同范围内的标准 Uniswap V2 和 V3 事实。至少有一个对应的 V2 池准入后，常规提交才开始使用新版本。固定块回归用两组 RPC 的正文、回执和按块哈希读取的池状态重建 Swap。

```sh
cd chain-parser-go
go test -race -count=1 ./internal/service \
  -run '^TestNative(BaseHistoryReplaysAerodromeV2Swap|OptimismHistoryReplaysVelodromeV2Swap)$'
```

连续窗口验收可选 `--chain base --pool-protocol aerodrome-v2-volatile` 或 `--chain optimism --pool-protocol velodrome-v2-volatile`。`--require-swaps` 将窗口内每个区块的 journal 与公开 `eth_getLogs` 对照。Router 的末块双向 ExactIn 与 ExactOut 由 `--quoter-rpc-urls` 指定的两家来源在相同块哈希下调用原池 `getAmountOut` 核对。ExactOut 还核对少一个输入单位时达不到目标。

```sh
python3.11 -B integration/tools/acceptance/public_evm_window.py \
  --chain optimism --pool-protocol velodrome-v2-volatile --commits 12 \
  --require-swaps --window-timeout 460 --max-finalized-age-seconds 2500 \
  --max-tail-blocks 4096 --block-stage-workers 2 --poll-interval-ms 7000 \
  --rpc-urls https://optimism-rpc.publicnode.com https://optimism.gateway.tenderly.co \
  --quoter-rpc-urls https://optimism-rpc.publicnode.com https://optimism.gateway.tenderly.co \
  --quote-binary dex-router/target/debug/dex-router --capture-directory "$xone_window"
```

使用同一 `--chain` 和 `--pool-protocol`、`--replay-directory "$xone_window"`、`--require-swaps` 及 `--quote-binary` 可对留存窗口逐块复验。Go 在空状态目录重建 journal，Router 从基线开始逐条消费。每个区块的四份报价核对各自快照、池和整数金额，末块同时复核留存的双源原合约响应。离线 Router 保留原始区块时间戳，临时进程的状态年龄上限覆盖该归档。

两份归档使用本地转发器依次呈现已最终化的两个固定高度，保留公开 RPC 的区块、回执及状态响应。报告中的 `historical_relay` 记录原始来源及现场观察的 finalized 高度。

| 归档 | SHA-256 |
|---|---|
| [Base Aerodrome V2](test/source/deployment-catalog/evidence/base-v2-historical-window-65027077.tar.gz) | `d437d8737244e6cbba6628059ea80c7c0966478651f8461b7aaa4e23e532fc7a` |
| [OP Mainnet Velodrome V2](test/source/deployment-catalog/evidence/optimism-v2-historical-window-160298303.tar.gz) | `d0add3e82d673b51dd0fab735f442d60bb14a8f7d7c2074d084324bd71e9681f` |

```sh
xone_replay=$(mktemp -d)
tar -xzf integration/test/source/deployment-catalog/evidence/base-v2-historical-window-65027077.tar.gz -C "$xone_replay"
python3.11 -O -B integration/tools/acceptance/public_evm_window.py \
  --chain base --pool-protocol aerodrome-v2-volatile --commits 6 --require-swaps \
  --replay-directory "$xone_replay/base-v2-historical-window-65027077" \
  --quote-binary dex-router/target/debug/dex-router
```

### EVM 工厂双源准入与重启

在 `chain-parser-go` 目录运行下面的命令。每组使用固定的主网高度、区块哈希和池创建事件。两台 RPC 分别验证候选、代码和状态，再重开本地目录复验。仅有一份成功结果时不能计入双源通过。

```bash
XONE_LFJ_MIXED_WINDOW=0 XONE_PUBLIC_EVM_FACTORY=1 go test -count=1 -timeout=45m -v ./internal/service \
  -run '^TestPublic.*FactoryAdmission$'
```

默认来源不可用时，可用 `XONE_PUBLIC_EVM_FACTORY_RPC_<十进制链ID>` 为该链指定两个已列入测试的公开 HTTPS 地址。两个地址必须使用不同主机，以逗号分隔。可用来源见 [Go 测试](../chain-parser-go/internal/service/catalog_runtime_public_test.go) 的各用例默认值及 `factoryRPCAlternatives`。不要传入私有凭据。例如，单独复验 Polygon 时可运行以下命令。

```bash
XONE_PUBLIC_EVM_FACTORY=1 \
XONE_PUBLIC_EVM_FACTORY_RPC_137=https://polygon.drpc.org,https://polygon.gateway.tenderly.co \
go test -count=1 -timeout=5m -v ./internal/service -run '^TestPublicPolygonFactoryAdmission$'
```

自定义来源的子测试名按顺序为 `source-1` 和 `source-2`。用 `-run` 过滤掉部分来源或协议只适合诊断。核对顶层测试明确显示 `PASS`，不能只检查进程退出码。两个不同主机也不能证明部署在独立故障域。 `XONE_LFJ_MIXED_WINDOW=1` 只检查 Avalanche 混合窗口状态，顶层工厂验收标为跳过。

#### Ethereum 与 OP Mainnet 逐笔回执

在 `chain-parser-go` 目录运行以下命令。仅显式指定的 Alchemy 公共入口和 OP 官方入口使用 `per-tx`。第二个来源仍使用 `bulk-auto`。首源逐笔下载完整回执集，保留交易顺序、原生承诺、固定块哈希及目录重启检查。日志中的 `discovery` 是发现阶段的耗时，不包含准入和重启。

```bash
XONE_PUBLIC_EVM_FACTORY=1 \
XONE_PUBLIC_EVM_FACTORY_RPC_1=https://eth-mainnet.g.alchemy.com/public,https://eth.drpc.org \
go test -count=1 -timeout=35m -v ./internal/service -run '^TestPublicEthereumFactoryAdmission$'

XONE_PUBLIC_EVM_FACTORY=1 \
XONE_PUBLIC_EVM_FACTORY_RPC_10=https://mainnet.optimism.io,https://optimism.gateway.tenderly.co \
go test -count=1 -timeout=15m -v ./internal/service -run '^TestPublic(VelodromeV2|Optimism)FactoryAdmission$'
```

公开节点可能对并行任务限流。同链工厂验收和进程联验请分开运行。要复验新发现的波动池，在仓库根目录运行以下命令。两端原合约在固定哈希上读取工厂、代币顺序、储备和费率，分别检查目标输入和少一个原子单位的输出。进程报告还会检查解析器重启前后的报价视图、路径与输入预算。

```bash
(
  set -e
  mkdir -p integration/artifacts/local
  run_dir=$(mktemp -d "$PWD/integration/artifacts/local/volatile.XXXXXX")
  (cd chain-parser-go && go build -o "$run_dir/owner" ./cmd/chain-parser)
  for sample in velodrome-v2 aerodrome-v2; do
    python3.11 -B integration/tools/acceptance/r02_public_factory_process.py \
      --case "$sample" --restart-owner --parser-bin "$run_dir/owner" \
      --router-bin "$PWD/dex-router/target/release/dex-router" \
      --capture-directory "$run_dir/$sample"
  done
)
```

#### Avalanche LFJ 固定块双向报价

下面的命令在仓库根目录运行，使用已经构建的 `dex-router/target/release/dex-router`。为同一次采集和回放显式启用树索引。目录校验访问官方 RPC 与 Tenderly，采集文件只记录官方 RPC 在块 29155735 的状态请求。固定块上的池状态由两个本机代理共用一份原件，缺项拒绝回放。区块头、链身份和两端原合约报价仍需要联网。

```bash
(
  set -e
  mkdir -p integration/artifacts/local
  run_dir=$(mktemp -d "$PWD/integration/artifacts/local/lfj.XXXXXX")
  export XONE_LFJ_BIN_TREE=1
  (
    cd chain-parser-go
    go build -o "$run_dir/owner" ./cmd/chain-parser
    XONE_PUBLIC_EVM_FACTORY=1 XONE_LFJ_MIXED_WINDOW=0 \
    XONE_PUBLIC_EVM_FACTORY_RPC_43114=https://api.avax.network/ext/bc/C/rpc,https://avalanche-mainnet.gateway.tenderly.co \
    XONE_LFJ_RPC_CAPTURE="$run_dir/state.jsonl" \
    go test -count=1 -v -timeout=25m ./internal/service -run '^TestPublicAvalancheLfjV21FactoryAdmission$'
  )
  python3.11 -B integration/tools/acceptance/r02_public_factory_process.py \
    --case avalanche-lfj-quote --parser-bin "$run_dir/owner" \
    --router-bin "$PWD/dex-router/target/release/dex-router" \
    --lfj-rpc-replay "$run_dir/state.jsonl" --capture-directory "$run_dir/quote"
)
```

普通双源测试默认用索引树。指定采集路径时，旧命令默认保留逐档读取。用 `XONE_LFJ_BIN_TREE=0` 可显式选择逐档对照。复验时检查两端的 121 个非空档位及完整状态摘要，再检查 `quote/report.json` 的四份同快照估算。此流程只验证固定高度，不覆盖连续区块或真实交易。

### 首批链区块解析窗口

Go Parser 的 `--parser-only` 可使用下表中的固定窗口采集和重放。每次采集保留两个公开 RPC 来源的响应，核对创池回执、已发布池范围、连续提交及交易事实。V3 窗口还核对新池初始化和流动性事件。传入 `--restart-owner` 会在目标块重启 Parser、复核恢复的快照并继续处理后继块。

| 链 | `--case` |
|---|---|
| Ethereum | `ethereum-v3-follow` |
| Base | `base-follow`、`slipstream-swaps-follow` |
| BNB Smart Chain | `bsc-v3-follow` |
| Arbitrum One | `arbitrum-sushi-v2-follow` |
| OP Mainnet | `optimism-velodrome-uniswap-follow` |
| Polygon PoS | `polygon-follow` |
| Avalanche C-Chain | `avalanche-lfj-follow` |

`slipstream-swaps-follow` 还需 `--slipstream-state-proof`，`avalanche-lfj-follow` 还需 `--lfj-v21-state-proof`。使用验收二进制和新的输出目录收集采集与重放结果。验收二进制以正常 owner 流程运行，按来源和进程阶段归档随机能力探测的区块哈希。重放只连接本机代理，使用原请求取得原 JSON-RPC 响应，并核对启动和重启各自的探测摘要与审计结果。已有归档若没有探测记录，需重新采集后才能通过离线验收。

新版采集在每次推进测试用的链头后等待一次实际能力探测完成，重放按相同顺序执行并消耗这些探测记录。较早的归档复验每次启动的首轮探测和逐块编号、哈希，报告标记为 `startup-only`。使用原能力证据有效期，过期或缺少原 RPC 响应时拒绝。生产 Parser 继续使用定时探测。

```sh
(cd chain-parser-go && go build -o bin/chain-parser-acceptance ./test/cmd/chain-parser-acceptance)

python3.11 -B integration/tools/acceptance/r02_public_factory_process.py \
  --case base-follow --parser-only --restart-owner \
  --parser-acceptance-bin chain-parser-go/bin/chain-parser-acceptance --capture-directory /path/to/base-capture

python3.11 -B integration/tools/acceptance/launch_parser_windows.py \
  --parser-acceptance-bin chain-parser-go/bin/chain-parser-acceptance \
  --evm-capture base-follow /path/to/base-capture \
  --output /path/to/parser-window-results
```

对其他窗口重复传入 `--evm-capture CASE DIRECTORY`。用 `--solana-capture DIRECTORY --solana-auditor /path/to/auditor` 加入 Solana 的两份连续 Bank，默认重验留存的独立 finalized RPC 响应。不同窗口各自批准池名单时，重复传入 `--solana-capture-scope DIRECTORY EXPECTED_POOLS`，其中目录必须已通过 `--solana-capture` 声明。共享池名单可通过 `--solana-expected-scope-pools /path/to/pools.json` 提供，适用于未单独指定名单的窗口。从采集目录之外提供批准的池名单。完整汇总可加 `--require-all-windows`，缺少窗口时输出覆盖矩阵并返回失败。主网终局、故障恢复、范围切换及协议变体仍有各自的验收项。 [Solana Bank 采集](../chain-parser-rust/docs/normal-yellowstone-recovery.md)

`--evm-jobs 2` 可同时运行两个留存 EVM 窗口。把历史耗时较长的窗口放在前面，避免尾部剩一个长窗口独自运行。每个窗口有自己的本机代理、Parser 状态目录和日志，汇总仍按参数顺序输出。默认逐个运行。Solana、BSC 签名和受控故障仍逐项复验。

可从干净的本地提交构建七个解析候选产物。使用满足模块要求的已安装 Go、Rust 1.90.0 和预先缓存的依赖。清单记录源码树、工具链、依赖锁和各角色产物摘要。

Linux release 构建需要 C/C++ 编译器、CMake、pkg-config、libclang、OpenSSL 和 libcurl 开发头。在 Debian Bookworm 上，libcurl 头由 `libcurl4-openssl-dev` 提供。构建器在检出和编译前检查 OpenSSL 与 libcurl 头。

```sh
python3.11 -B integration/tools/acceptance/parser_build_manifest.py \
  --commit "$(git rev-parse HEAD)" --output /path/to/parser-candidate

python3.11 -B integration/tools/acceptance/launch_parser_windows.py \
  --candidate-build-manifest /path/to/parser-candidate/manifest.json \
  --candidate-build-manifest-sha256 "$approved_build_manifest_sha256" \
  --evm-capture base-follow /path/to/base-capture \
  --capture-sha256 /path/to/base-capture "$approved_capture_sha256" \
  --run-parser-faults --output /path/to/parser-candidate-results
```

从同一可信发放渠道分别取得候选清单摘要和原 `capture.json` 摘要。指定候选后，汇总器从清单选择本次执行的文件，并在执行前后逐个验证。显式提供的自定义二进制需与该角色的内容一致。本机故障测试也可直接使用候选目录中的三个角色。候选构建绑定单列，现场生产发布的来源、故障域和主网 SLO 继续核对。

Solana `capture-native-archive --parser-only` 也接受相同的候选清单和摘要参数，并记录原采集 Parser、审计器、配置和池目录摘要。汇总时固定原 `capture.json`，可以把该次采集记录与候选清单核对。旧归档沿用原数据复验，其采集进程只在原数据已记录构建身份时纳入这项核对。

已部署的 Solana Parser 使用 `capture-deployed-native-archive`。在能读取该进程 `/proc/PID/net/tcp*`、`/proc/PID/fd` 和已封存 WAL 的 Linux 节点运行。采集直连副本的 mTLS API。每次握手后、发送 bearer 前，按实际 TCP 四元组核对连接已建立且对应 socket 由指定 Parser PID 持有，支持 Parser 使用通配监听地址。现场使用无地址或端口转写的副本直连路径，Kubernetes 使用实际 Pod 地址及其证书对应的 DNS。运行身份、公开配置、发布回执和复制的 WAL 通过复验后，输出可供 `replay-native-capture` 使用的 version 3 归档。

独立批准 `version: 1`、`scope: SOLANA_DEPLOYED_OWNER_CAPTURE` 的 JSON。`manifest_sha256`、`owner_public_hash`、`catalog_sha256` 固定候选、运行配置公开摘要和目录。`chain_key`、`genesis_hash`、`owner_assignment_version` 固定链身份。`owner_origin`、`listener_address` 和 `peer` 固定直连地址、进程监听地址及 `tls_peer_sha256`、`tls_peer_ip`、`tls_peer_port`。`topic_sha256` 是 Kafka topic 名称的摘要，`topic_id` 是物理 Topic UUID。两条发布的序号都须高于 `after_sequence`。

`source` 填公开的 Yellowstone 来源 ID、直连端点和验收预算，保留 `require_native_receipt_details_witness: true`。传入 `failover_sources` 时每项提供 `source_id`、`endpoint` 和 `allow_loopback_plaintext`。`owner_rpc_origins` 记录 owner RPC origins。`witness_origin` 固定独立 finalized RPC 的 origin，`witness_sha256` 固定完整 URL 摘要。采集包保存公开配置投影和摘要，凭据及完整见证 URL 通过本机文件提供。源配置字段见 [采集工具](tools/acceptance/parser_solana_deployed.py)。

```sh
python3.11 -B integration/tools/acceptance/r01_public_catalog_solana_bank.py capture-deployed-native-archive \
  --deployment-plan "$plan" --deployment-plan-sha256 "$plan_sha256" \
  --candidate-build-manifest "$manifest" --candidate-build-manifest-sha256 "$manifest_sha256" \
  --owner-pid "$host_pid" --archives "$sealed_wal_root" --catalog "$approved_catalog" \
  --parser-token-file "$token_file" --parser-tls-ca-file "$client_ca" \
  --parser-tls-cert-file "$client_cert" --parser-tls-key-file "$client_key" \
  --witness-endpoint-file "$witness_url_file" --expected-scope-pools "$approved_pools" \
  --auditor "$source_evidence_rust" --output "$new_capture"
```

范围交接使用 `--expected-scope-handoff`。采集包内的 `references.json` 提供与 `capture.json` 一致的两个发布引用，供下方独立只读 Kafka 取证。严格汇总复核独立固定的采集摘要、池范围、Kafka 两条已提交 Unit 和物理 Topic UUID。部署附件 version 2 同时保留两次配置读取及发布连接的内核归属记录。早期 version 1 附件仍可离线复验，部署候选的严格封版需要补采这份连接归属证据。

普通 Solana 父子 Bank 采集通过认证接口读取最近一对已提交的原生 Bank。两条实际 journal 记录的摘要一并写入 `capture.json`，离线复验时逐条与原生封存重放核对。独立开发采集兼容旧 Parser 的基线接口，部署采集要求正式发布接口。两种方式均要求独立 finalized RPC 见证和原生归档验证。

EVM 状态见证使用两个 HTTPS RPC，由相互独立且不同于该采集用例 Parser 来源的运营方提供。校验拒绝已知同运营方的 Alchemy 和 Blast API 域名被用于重复作证。它按末块哈希核对实际发布池的原合约状态，报告列出已核对的字段。

```sh
python3.11 -B integration/tools/acceptance/parser_pool_witness.py \
  --case base-follow --parser-report /path/to/base-capture/report.json \
  --witness-url "$witness_a" --witness-url "$witness_b" --output /path/to/base-state.json
```

汇总时对同一个 `--evm-capture` 加 `--evm-pool-witness CASE FILE URL_A URL_B`，会从留存的原始响应重算池状态，并核对本次 Parser 回放发布的末块引用。可选补充证据包括 `--solana-scope-handoff CAPTURE EXPECTED_SCOPES`、`--bsc-parlia-owner UNIT BUNDLE TRUST_ROOT COMMIT_ID --source-evidence-bin BIN` 和 `--run-parser-faults`。用 `--retained-parser-fault-report FILE` 登记的旧结果显示为未重新执行。

Slipstream 的固定用例核对配置窗口内的完整 ticks、所有观察数组位置、动态及 unstaked 费模块、逐 origin 费用和账本状态。LFJ 核对所有非空 bin、双向边界、费用参数及 Parser 发布的 Oracle 当前与下一条样本。报告保留观察条数，空环和未启用的样本可据此识别。若采集启用了专用 proof RPC，其主机指纹也用于检查见证来源。

Avalanche 的 `avalanche-lfj-follow` 可将已固定摘要、包含解析器重启的双源归档直接交给 Go 验收进程和同一个 Router。下面的 `--parser-only` 选择原有的解析归档输入，`--follow-router-bin` 加入逐块报价检查。输出目录必须尚未创建。原始窗口未包含 V3 工厂代码。先按原归档中的区块哈希向两家固定来源补采 `eth_getCode`，将附录与原归档分别封存。离线复验时，`FACTORY_SHA256` 取自独立保存的附录摘要。Go 根据部署目录核验工厂代码后发布 V3 身份。

```sh
python3.11 -B integration/tools/acceptance/avalanche_factory_archive.py \
  --replay-directory "$CAPTURE" --expected-capture-sha256 "$CAPTURE_SHA256" \
  --output "$FACTORY_ARCHIVE"

python3.11 -B integration/tools/acceptance/r02_public_factory_process.py \
  --case avalanche-lfj-follow --parser-only --lfj-v21-state-proof \
  --parser-acceptance-bin "$PARSER_ACCEPTANCE" --follow-router-bin "$ROUTER" \
  --replay-directory "$CAPTURE" --expected-capture-sha256 "$CAPTURE_SHA256" \
  --follow-factory-archive "$FACTORY_ARCHIVE" --follow-factory-sha256 "$FACTORY_SHA256" \
  --capture-directory "$OUT"
```

每次推进归档链头前，等待 Router 的快照引用与 Go 当前提交完全一致。检查创建块、48 个后续块、原目录重启和两个后继块。空 LFJ 池应拒绝报价，注资后检查两个单池及混合路径。金额按独立整数公式复算，限于 V3 当前 tick 区间和 LFJ 当前活跃 bin。报告保存在 `report.json` 的 `router_follow`。历史时间使用测试配置的年龄上限，逐块等待不衡量持续追块吞吐。

Base 的历史创池回补使用 finalized、原生完整性及 Slipstream 工厂配置。启用历史任务后，在 `history.evm_rpc_urls` 的 `evm:8453` 下配置两个独立运营方的归档 RPC。历史任务核验并封存旧创池证据，正常 owner 在当前锚点读取池状态，再通过常规池范围扩展提交。固定 `slipstream-swaps-follow` 窗口仍要求原窗口各锚点的状态证明。

`slipstream_history_window.py` 单独验收历史发现与近期准入。使用 `chain-parser-acceptance`，传入已终局的 `--current-height` 和 `--current-hash`，以及两个 `--rpc`、两个 `--history-rpc`、一个 `--proof-rpc` 和两个与 owner、归档及 proof 来源独立的 `--witness-rpc`。脚本先确认池尚未准入，再由验收二进制调度旧创池块。随后检查近期状态发布、同锚重启、两块连续提交及末块目标池的双源状态。用同一组输入和 `--replay-directory` 从封存资料离线复验。若只完成了 owner 采集，可加 `--state-witness` 提供针对同一末块和目标池独立采集的 RPC 记录，离线复验后生成完整封存包。报告单独记录后继块中的目标池 Swap 数量，原固定窗口仍独立验收。

`--require-stage1-evidence` 同时检查 8 条链、16 个组合的窗口回放、同一 EVM 用例的状态及重启、Solana 精确池范围和交接、BSC 持久回执验签及本次受控故障演练。BSC 使用 `--bsc-parlia-capture DIR ROOT COMMIT --source-evidence-bin BIN`，信任根与提交摘要从目录之外提供。汇总始终记录缺项。主网 SLO、物理故障域和同一发布构建的来源仍有各自的验收。

#### 解析阶段统一验收

`--stage1-solana-rwx-plan APPROVAL SHA256` 复验 Solana 两份 Bank 交换卷的现场互斥证据。缺少该证据时，严格封版列出 `solana_bank_exchange_cross_node_locks_and_physical_storage`。普通窗口回放和本地锁探针仍可单独运行。先按[部署说明](../deploy/solana/README.md)使用现场模式采集，固定采集计划与完整报告，包含 UTC 与单调钟观察区间。主卷三个角色完成配置后才能配置备卷。同一内核上打开同一探针目录的角色须观察到一致的锁文件设备号与 inode。每卷交接完成后，三个角色依次以 `detach` 确认已关闭锁文件，随后创建者才能清理。缺少这些记录的旧报告可用于诊断，严格封版需重新采集。

独立批准文件为 JSON，使用 `version: 1`、`scope: STAGE1_SOLANA_BANK_RWX`、候选 `manifest_sha256`、首批链 `targets_sha256`，并固定同次 Solana 现场可用区中断案例的 `case`、`event_id` 和 `capture_sha256`。`preflight_window_unix_ns` 是该案例之前独立批准的采集区间，`clock_uncertainty_ms` 是控制端 UTC 不确定度。`rwx_plan`、`lock_report`、`kubernetes`、`provider` 四项均为相对批准文件的 `{path, sha256}`。计划中每份卷的 `volume_id` 使用对应 PVC UID。

`kubernetes` 使用 `version: 1`、`scope: SOLANA_BANK_KUBERNETES_INVENTORY`、`cluster_id`、`observation_unix_ns` 及 `nodes`、`pods`、`pvcs`、`pvs` 四个原始 Kubernetes 对象数组。保留探针辅助 Pod 与实际工作负载 Pod。`provider` 使用 `version: 1`、`scope: INDEPENDENT_SOLANA_BANK_RWX_TOPOLOGY`、同一 `cluster_id` 与 `observation_unix_ns`，记录经独立核对的物理节点和存储来源。两份设施观察须覆盖锁探针区间，且处于批准的预检窗口内。`nodes` 每项包含 `provider_id`、`host_id`、`region`、`zone`、`zone_id`；`volumes.primary` 和 `volumes.backup` 分别记录 `namespace`、`claim`、`claim_uid`、`pv_uid`、`csi_driver`、`volume_handle`、提供商 `storage_id`、可访问的 `zone_ids` 和三个 `actors`。每个 `actors` 条目包含辅助 Pod 的 `namespace`、`pod_name`、`pod_uid`、`container`、`node_name`、`mount_path`、`mount_source`、`mount_root`，以及独立核对的 `workload`，其中包含实际业务 Pod 的 `namespace`、`pod_name`、`pod_uid`、`container`、`node_name` 和生效的 `manifest_dir`。两端 Parser 的工作负载身份须匹配本次现场中断案例已经校验的节点和 Pod。锁验证逐条离线重演持锁、竞争、释放与清理记录，设施身份以独立批准的原件为准。

辅助和业务容器的实际清单需记录 `containerStatuses`。`runAsUser` 按容器覆盖 Pod 的顺序确定，须与探针观察的 UID 一致。有效 `runAsGroup`、`fsGroup` 或 `supplementalGroups` 至少一项须包含交换卷 GID。Parser 的运行容器名与容器 ID 也须匹配现场中断案例。

批准中另记录 `source_transition_approval_sha256`，匹配本次已验证的 Solana 切源批准。`exporters.primary` 和 `exporters.backup` 分别指定独立批准的 validator `agave_sha256`、插件 `yellowstone_sha256`、原始配置文件 `native_config_sha256` 与 `geyser_config_sha256`、镜像 `image_id` 和固定摘要的 `runtime` 观察文件。现场回执使用 `version: 2` 和 `scope: INDEPENDENT_SOLANA_BANK_EXPORTER_RUNTIME`，记录候选清单、观察窗口、进程和容器身份、二进制及配置摘要、端点摘要和 `native_config` 投影。现场验收还核对 `source_role`、`lock_report_sha256`、`process_credentials` 和 `manifest_inode`，确保回执属于本轮锁报告对应角色。已有 v1 回执须用 v2 采集工具重采。观察窗口须覆盖探针，容器须匹配原始运行状态，来源 ID 与端点摘要须分别匹配同一 Kafka Topic 上审计过的主备原生提交。两个导出器可以共用物理节点，须为不同的业务 Pod、容器和进程。

在主备 exporter 所在的 Linux 节点分别运行 `tools/acceptance/parser_solana_exporter_runtime.py`。独立观察方固定批准文件 SHA-256。批准包含 `version: 1`、`scope: SOLANA_BANK_EXPORTER_RUNTIME_APPROVAL`、候选 `manifest_sha256`、`source_role`（`primary` 或 `backup`）、节点 `boot_id`、`window_unix_ns`（起止两整数）、`listener`（`address`、`port`）、`endpoint_sha256`、`agave_sha256`、`yellowstone_sha256`、`native_config_sha256`、`geyser_config_sha256`、`native_config` 投影（`chain_key`、`source_id`、`manifest_directory`、`shared_reclamation`），以及三个绝对文件路径 `native_config_path`、`geyser_config_path`、`plugin_path`。`pod` 包含实际业务 Pod 原件的 `snapshot_sha256`、容器名 `container`、`container_id`、`pod_uid`、`image_id`。用独立留存的 Kubernetes 原始 Pod JSON 校验运行容器，采集进程从目标 PID 的 cgroup 核对同一容器 ID。

现场批准方确认完整来源 URL 与监听地址的对应关系，包括 DNS、TLS 和代理路径。URL 放在权限为 `0600` 的单行普通文件中，摘要使用 URL 字节本身。两个配置文件须在 exporter 启动及整个观察区间保持不可变。观察方从部署原件核对这一前提并独立固定完整文件摘要，采集程序核对两次观察中的路径、投影、文件身份及摘要。绝对路径的各级组件须为实际目录或文件。使用 ConfigMap 或 Secret 时可用只读 `subPath` 挂载到固定文件路径，使实际启动参数指向普通文件。观察方须有权读取进程所在 Linux 主机的 `/proc/<PID>` 及进程根目录。先对两个 exporter 完成第一次采样，再执行原锁探针，等探针结束后对两个 exporter 完成第二次采样。按现场时钟误差留出两端余量。以下命令在仓库根目录运行，两个角色分别提供对应 PID、批准文件和独立摘要。

```bash
tool=integration/tools/acceptance/parser_solana_exporter_runtime.py
python3 "$tool" --approval approval.json --approval-sha256 "$APPROVAL_SHA" sample \
  --pid "$EXPORTER_PID" --endpoint-file endpoint.private --pod-status exporter-pod.json --output before.json
# 两个首次样本留存后执行原锁探针并独立固定其报告摘要，待探针结束后再采样
python3 "$tool" --approval approval.json --approval-sha256 "$APPROVAL_SHA" sample \
  --pid "$EXPORTER_PID" --endpoint-file endpoint.private --pod-status exporter-pod.json --output after.json
python3 "$tool" --approval approval.json --approval-sha256 "$APPROVAL_SHA" seal \
  --before before.json --before-sha256 "$BEFORE_SHA" \
  --after after.json --after-sha256 "$AFTER_SHA" \
  --lock-report rwx.json --lock-report-sha256 "$RWX_SHA" --output exporter-runtime.json
```

独立留存两个样本的各自摘要。封存时核对进程、可执行映射文件、TCP 监听 inode、业务 Pod、挂载和配置在两次观察中一致，并与锁报告同角色的实际 Bank 目录 inode 匹配。实际 exporter 的有效 UID 和文件系统 UID 均须匹配探针 UID，文件系统 GID 或一个补充组须匹配 Bank 目录 GID。输出只记录摘要、身份和批准的配置字段。将最终观察文件的独立 SHA-256 放入对应 `exporters.<角色>.runtime`。本地预检使用 `LOCAL_SOLANA_BANK_EXPORTER_RUNTIME_APPROVAL`、`solana:localnet`、`pod: null` 和组件范围的锁报告，封存范围为 `LOCAL_SOLANA_BANK_EXPORTER_RUNTIME`。

`--stage1-field-source-plan APPROVAL SHA256` 按同一候选构建复验首批八链的独立来源。批准文件使用 `version: 1`、`scope: STAGE1_FIELD_SOURCE_EVIDENCE_APPROVAL`、`manifest_sha256`、`targets_sha256` 和以链键索引的 `chains`。每条链用 `transition` 固定原生切换批准，用 `topology` 固定独立核对的设施原件，两项都使用 `{path, sha256}`。EVM 使用带实例回执和 Kafka 原件的 v3 正文切换批准，Solana 使用带原始 Kafka COMMIT 摘要的双 Bank 来源切换批准。

设施原件使用 `version: 1`、`scope: INDEPENDENT_CHAIN_SOURCE_TOPOLOGY`、`chain_key`、`observation_unix_ms` 及 `sources.primary` 和 `sources.backup`。两端分别填写设施记录核对后的 `operator`、`endpoint_sha256`、`control_plane_id`、`physical_zone_id`、`network_domain_id`。同一个设施或网络在不同账号中仍使用同一标识。验收核对两端和三个 Kafka 已提交尾端的实际来源，并要求观测时间落在原件窗口内。八条链都通过才关闭来源独立性待验项。其余现场缺项及所需原件继续由报告逐项列出。

为同一个候选构建运行 `launch_parser_windows.py --require-stage1-seal`，传入候选清单及独立摘要。这个入口复用窗口、原生接管和常态 SLO 的实际复验。窗口输入按原参数提供。对每个普通 EVM 状态见证另传 `--evm-pool-witness-sha256 CASE SHA256`。为原始窗口补 `--capture-sha256 DIR SHA256`，BSC 使用原 `owner-capture.json` 的独立摘要。Solana 保留双方原生提交记录、原捕获的同候选 owner 构建及独立池范围批准。绑定候选执行 `--run-parser-faults`。该入口在受控本地 Kafka 场景中保留两台 Router 的私有 mTLS 响应，复核相同发布引用、Topic ID、游标，以及空状态目录下拒绝旧主后从新主恢复。现场输入使用 `--field-slo-plan` 与 `--field-operational-plan`。

`summary.json` 的 `stage1_seal` 汇总本次实际复验，列出候选可执行文件、覆盖组合、固定窗口、常态同窗、实地接管、可重新载入的快照及缺项。现场接管结果附 Router 核对的旧主、接管、后续提交引用、Kafka Topic UUID、JournalUnit 摘要、物理游标和双方一致的历史缺口。报告分别给出可机器复验前置条件 `prerequisites_verdict` 和阶段结果 `verdict`。严格入口对未证实范围给出 `INCONCLUSIVE` 并返回非零，原窗口验收入口仍可逐案使用。 [阶段划分](../XONE_SYSTEM_DESIGN.md#241-阶段划分)

**空盘且 Kafka 日志已过保留。** 升级 Parser 前先应用 [PostgreSQL 迁移](postgres/schema.sql)。正常提交原子投影提交序号和含完整引用、历史缺口及物理游标的恢复证据。空盘 owner 取得新租约并完成事务 fencing 后，在原 Topic UUID 读取日志起始、稳定末端和高水位。三者都须等于最后 Unit 应用游标加一个 Kafka 事务标记的偏移量，才可从当前可信链状态发布新基线。额外偏移、Topic 被重建、未决提交或证据缺失时继续拒绝恢复。旧行自升级后的正常提交起积累证据。历史缺口归档仍需对应的独立原件。

**快照远端发布与恢复。** 本地保留完整的 `bootstrap.pb`。超过 1 MiB 的新快照按 1 MiB 切片，最后一片可以更短。远端逐片校验后才发布清单，`shard_sha256` 按顺序列出摘要。先升级读取端，再开启新写入端。读取端兼容没有分片字段的旧清单，分片和完整载荷都通过校验后才可激活。规范日志的 `CHECKPOINT_AVAILABLE` 头随同一代后续事务发布，不能代替清单验证。

Rust 在线解析器启用公共快照自动回收时，需同时启用 `reclaim_enabled` 和 `auto_reclaim`，配置保留策略、发布周期、预算和管理认证。发布前优先续作未完成的回收，每次最多处理一个对象。远端不可验证时保留本地证据。此机制与 Solana Bank 交换文件的保留策略独立。

**解码失败记录。** 使用 Kafka 和原件归档的 Go 解析器需预建 `deadletter.decoder.v1` 并授予生产者写权限。排查工具按链和事件 ID 去重，根据相对位置与 SHA-256 查验原件。发送与本地确认之间中断会重发同一键，排查工具不得把这些消息作为区块提交或水位。
使用 Kafka 的 Solana Yellowstone 解析器也需预建该主题并授权，沿用同一信封，`height` 为 slot（未知时为 0），来源、会话和首次发生时间仅在本地待发队列中保存。
以状态目录下的 `yellowstone/` 为根，按 `raw_object` 的 `段目录/frame/序号#偏移:长度` 读取 RocksDB 键值中的 protobuf 字节，偏移从值首字节算起。
`archive_object` 的 `归档根#记录SHA256/frame/序号#偏移:长度` 提供完整键值的摘要，活动段轮换后可据此在归档段匹配同一键，原件已回收也仍会发布元数据。
本地已确认标记有界清理，极少数被清理的旧记录可能再次以同一 key 发布，消费者按 key 去重。

**快照交付。** 将 owner 发布的规范 `manifest.json` 和 `bootstrap.pb` 字节保留在一起。在获批原生观察账号下，对同一引用运行 `source-evidence --observe-parser-checkpoint --require-tail-tip --unit-out FILE`，保存原始单元和含 `commit_payload_sha256` 的 v3 回执。观察失败时重取同一组证据并使用新输出名。严格汇总要求 v3 回执和原件摘要一致，v2 回执仍可查看复验结果。离线单件回放用候选 `dex-router --verify-routing-checkpoint`，传入 `--checkpoint-manifest`、`--checkpoint-payload`、`--checkpoint-journal-unit` 三个文件及同名的 `-sha256` 参数。Router 使用正常解码、快照复原和图初始化路径，核对整个快照与 JournalUnit 一致。

可通过 Go 或 Rust owner 已获批的私有 `POST /internal/checkpoints` 立即发布本地归档。从响应 `public_checkpoints` 取目标链引用对应的 `manifest_path`，复制该目录的原始 `manifest.json` 和同目录 `bootstrap.pb`。用返回的 `manifest_sha256` 和 manifest 内的 payload 摘要核对文件，然后立即对同一引用采集 v3 尾端回执。若尾端已推进，从新发布的归档重新采集。当前 Bootstrap HTTP 接口单独返回 protobuf，正式交付使用归档发布时生成的 manifest。

统一入口传入 `--stage1-snapshot-plan APPROVAL SHA256`。独立批准使用 `version: 1`、`scope: PARSER_STAGE1_ROUTER_CHECKPOINTS`、候选 `manifest_sha256`、`targets_sha256` 和以条目标识为键的 `snapshots`。每个条目固定 `chain_key`、`checkpoint_manifest`、`checkpoint_payload`、`journal_observation`、`journal_unit` 和完整的 `expected_pools`。四个文件项使用相对批准文件的 `path` 及独立 `sha256`，每个池列出 `pool_id`、`protocol` 和 `adapter_version`。与已核验窗口引用完全一致时，`field_case` 填 `null`。较新快照绑定现场后续提交，`field_case` 填现场用例的 `name` 和 `router_approval_sha256`。结果保留四份原件、Router 复验报告、物理游标和历史缺口，并逐组合列出合格与缺项。

EVM 条目的 `evm_state_witnesses` 为数组，每项填写对应 `case`、固定 `{path, sha256}` 的 `capture` 及两个 `witness_urls`。复验用候选 Router 的 `--checkpoint-pool-state-out FILE` 导出实际载入的池，再按交付区块哈希复核双源原始 RPC 中的身份及储备、tick 等协议所需状态。可以复用已复验同块且同摘要的固定窗口见证。含有扩展手续费或 Oracle 状态的 Uniswap V3 和 Pancake V3 快照，还须保留对应的同块 getter 原始响应。较新现场快照使用 `parser_delivered_evm_state.py` 采集同块见证，验收从同一物理 Topic 的已复验来源拓扑取得 owner 端点及运营方用于独立性核对。Solana 则将交付的原始 Unit 与通过冻结 Bank 重建核验的那一份 Unit、Topic UUID 和物理游标逐项比对。

**Solana 来源切换。** 在获批切换前启动只读尾端观察器，给主源留出一对连续父子 Bank。观察器复用 PostgreSQL 和 Kafka 连接，在每条发布仍是已提交尾端时以 PostgreSQL 主节点前后核对当前写者并保留原始单元。主源末个 Bank、备用源首个 Bank 和紧接的备用 Bank 必须连续，漏掉一条时需重新取证。

```sh
source-evidence --observe-solana-source-tips --config "$observer_config" \
  --chain solana:mainnet-beta --primary-source "$primary_source_id" \
  --backup-source "$backup_source_id" --window-ms 120000 --poll-ms 50 --out "$new_tip_directory"
```

配置沿用检查点观察器，须填独立取得的 `kafka.expected_topic_id`。`primary.json`、`backup_first.json`、`backup_continued.json` 为含 `commit_payload_sha256` 的 v3 观察原件，各自配同名 `.pb`。在两个部署采集计划中，分别用 `primary.json` 和 `backup_continued.json` 的完整 `reference` 作为 `bank_pair_end`，重新批准各计划摘要。采集使用 `native-bank-pair?ending=N` 读取精确的同范围 Bank 对，随后等原 WAL 封存。端点只由持有当前租约的 owner 提供，可读取同范围和 canonical epoch 内最近 1024 个 journal 序号的已提交回执。切源引起 writer epoch 提升时，仍可查同一副本留存的主源回执。WAL 保留范围继续由原预算控制。

候选 `source-evidence-rust --verify-committed-stream-source FILE --expected-unit-sha256 SHA` 校验规范编码并复算池状态摘要，输出来源、会话、WAL 和 Bank 承诺。完整阶段入口加 `--stage1-solana-source-plan APPROVAL SHA256`，同时传入对应的两个正常 Solana 窗口。逐笔 `source-evidence --observe-parser-checkpoint-tip --unit-out FILE` 继续适用于已知且仍是当前尾端的引用。

来源批准使用 `version: 1`、`scope: STAGE1_SOLANA_SOURCE_TRANSITION`、`manifest_sha256`、`targets_sha256`、`chain_key`、`sources`、`primary_capture_sha256`、`backup_capture_sha256` 和 `checkpoints`。在 `sources.primary` 和 `sources.backup` 独立固定不同的 `source_id`、`operator` 和 `endpoint_sha256`。在 `checkpoints.primary`、`backup_first`、`backup_continued` 中分别为 `observation` 和 `unit` 提供相对路径与摘要。复验将原始提交与同一候选的两个独立冻结 Bank 窗口逐一核对。主源末块的账户范围与内容承诺须等于备用源首块独立重建的父账户承诺，备用源继续发布时也须保持同样的父账户连续性。旧归档仍可复验，严格切源须由本次候选审计器重建这些承诺。来源故障的触发、物理故障域和错就绪仍需现场取证。

**Solana 留存 Kafka 双 Bank。** 在获批只读 Kafka 配置中填写独立取得的 `kafka.expected_topic_id`。从原 `capture.json` 按顺序将两个 `published_banks[*].snapshot_ref` 保存为 JSON 数组。运行 `source-evidence --observe-solana-retained-pair --config FILE --references FILE --out NEW_DIR`，留存 `receipt.json`、`first.pb`、`second.pb`。命令在真实 `read_committed` 区间中重新核对完整事务和 Bank 引用，支持从仍在 Kafka 保留范围内的提交补采。现场当前尾端仍用 `--observe-parser-checkpoint-tip` 同时核对当前租约。

统一入口给每个 Solana 同范围窗口或范围交接传入 `--solana-retained-pair CAPTURE APPROVAL SHA256`，并传入独立的 `--capture-sha256`。批准文件使用 `version: 1`、`scope: STAGE1_SOLANA_KAFKA_PAIR`、`capture_manifest_sha256`、`topic_id`，并以 `path` 与 `sha256` 固定 `observation`、`first_unit`、`second_unit`。严格复验使用逐条记录 `commit_payload_sha256` 的 v2 留存回执，将 Broker 物理游标、事务生产者、两份原始单元、冻结 Bank 来源和复算池状态逐一对齐。来源切换的实时尾端证明须对应同一组物理提交。

**EVM 区块正文来源切换。** 开启 Go Parser 的原始证据留存，在获批的私有接口为三个实时尾端逐次读取 `GET /internal/chains/{chain}/committed-body-source/{unit_sha256}?sequence=N`。每次使用 `source-evidence --observe-parser-checkpoint-tip --unit-out FILE` 将 PostgreSQL 当前写者和 Kafka 原始 JournalUnit 与同一完整引用绑定。最后用 `source-evidence --observe-parser-journal --old-checkpoint PRIMARY --new-checkpoint BACKUP_CONTINUED --units-out NEW_DIR` 留存 v3 事务区间和所有原始 Unit。现场留存实际故障事件和来源独立性证据，用于故障域验收。

单件复验用 `source-evidence --verify-committed-evm-body-source RECEIPT --expected-receipt-sha256 SHA --unit FILE --expected-unit-sha256 SHA`，复算原始 RPC result 对应的区块头及交易承诺，并核对完整引用、提交类型和规范 Kafka 单元。正常解析使用逐交易原文回退时仍可发布，完整 JSON 正文的单来源证明只在相应正文可独立复验时提供。该报告的端点归因范围是已验证区块正文。池状态、回执、终局和物理故障域有各自的采集及验证路径。

统一入口加 `--stage1-evm-body-source-plan APPROVAL SHA256 --source-evidence-bin BIN`。批准文件使用 `scope: STAGE1_EVM_BODY_SOURCE_TRANSITION`、候选 `manifest_sha256`、`targets_sha256`、`chain_key`、`sources`、`checkpoints` 和 `interval`。在 `sources.primary`、`sources.backup` 独立固定不同的 `operator` 和 `provider_sha256`，后者为 Parser 配置的正文 RPC URL 的 SHA-256。对 `checkpoints.primary`、`backup_first`、`backup_continued` 分别提供 `checkpoint`、`receipt` 和 `unit`。它们与 `interval` 都用相对批准文件的 `path` 和独立 `sha256` 指定。`version: 1` 复验由对应候选工具运行，覆盖提交和正文的关联。

使用 `version: 2` 时，在三次尾端观测前后用 `parser_runtime_receipt.py capture` 留存同一 Linux `go-parser` 进程、可执行字节和监听 socket 的前后证据。每次尾端使用 `parser_field_evm_body_capture.py --parser-url URL --parser-url-sha256 SHA --chain-key CHAIN --sequence N --unit-sha256 SHA --parser-token-file FILE`，同时提供 `--parser-tls-ca-file`、`--parser-tls-cert-file`、`--parser-tls-key-file` 和 `--output-directory`。该入口保留原始 `receipt.json` 与同一 mTLS 连接的 `wire.json`。各 `checkpoints` 项增加 `wire` 文件固定，顶层 `runtime` 提供 `before`、`after` 文件固定及 `clock_uncertainty_ms`、`max_checkpoint_distance_ms`。复验将三次 HTTPS 请求和 Kafka 尾端的时间范围与同一批准进程对齐，核对监听地址、证书指纹及原始响应摘要。`evm_body_source_transition.recorded_owner_build_verified` 记录候选进程绑定结果。上游物理故障域仍需独立现场验收。

用于现场封版时，使用 `version: 3` 的批准，在 v2 字段基础上增加相对批准文件的 `units_directory`。三次请求均在能读取 owner `/proc` 的 Linux 节点上运行，并提供 `--owner-pid "$owner_pid"`。采集器在发送 HTTP 前核对已连接 TCP 四元组和持有 socket 的 owner。复验将每份 `wire.json` 的连接归属与前后回执及原始响应绑定，由同一候选的 Go 取证器复核整个 Kafka 区间，包含期间发生的作用域撤销。`recorded_owner_accepted_sockets_verified` 和 `raw_journal_units_verified` 分别记录两项结果。v1、v2 批准仍可独立复验正文及提交。

用留存 Solana RPC 响应通过严格检查时，为每个同范围或交接捕获提供 `--capture-sha256 DIR SHA256`，从独立渠道取得摘要。采集清单须包含前后两个 Bank 的原始 RPC 响应摘要。旧清单可从独立 finalized RPC 重新取证，使用 `--witness-endpoint` 执行实时核对。普通池名单与交接的 `before`、`after` 文件从采集目录之外提供，各自使用 `--solana-scope-sha256 FILE SHA256` 固定独立批准的原始文件摘要。严格汇总要求交接的 `after` 范围在某个严格通过的同范围双 Bank 捕获中实际完成复验。使用 `--require-stage1-seal` 时，交接和对应的双 Bank 捕获必须来自同一 Kafka Topic。验收同时比对 Topic UUID 和名称摘要，同名重建后需在新 Topic 上重新采集相匹配的记录。若两 Bank 在同一批准范围都发布三种协议，一个捕获即可计入 Raydium CPMM、Raydium CLMM 和 Orca 三组。

使用 `--case slipstream-active-history-follow --active-evidence-directory DIR` 可复用活跃 WETH/USDC 窗口的留存响应，检查固定旧创池、近期动态准入、重启及三个指定 Swap。`DIR` 包含 `recorded-rpc.json.gz`、两份 `active-witness-*.json`、两份 `oracle-witness-*.json.gz` 和可选的 `ticks-witness-*.json.gz`。脚本核对固定哈希、Multicall 代码、执行高度、原始调用和返回值，并把见证绑定到新封存。离线运行使用同一用例、验收二进制和来源参数，加 `--replay-directory` 及新的输出目录。完整封存可通过 `--expected-capture-sha256` 核对原清单。早期封存若缺工厂代码的固定哈希负控，需要由原历史来源补录。

对活跃窗口增加 `--proof-window-outage=-32602` 或 `--proof-window-outage=-32603` 可验证历史池准入遇到证明窗口限制时的恢复。每种故障须单独采集，采集时至少观察两次真实准入失败，完整保留重试产生的探测记录。离线回放至少要观察一次同类失败。两者都须确认新池被拒绝、旧快照未变、历史任务已完成，才可释放证明。专用证明代理全程离线，仅在首个近期块对已留存的目标池证明请求返回指定错误。解析器须记录证明窗口不可用，保留单池基线并明确拒绝目标池。释放后要求重新请求被拦截的证明，完成准入、同盘重启、跟块与独立末态复核。仅在本机代理模拟故障。该模式不补足 `48157125–48157130` 的原始历史证明。

```sh
python3.11 -B integration/tools/acceptance/slipstream_history_window.py \
  --case slipstream-active-history-follow --parser-acceptance-bin "$PARSER_ACCEPTANCE" \
  --sources-file "$SOURCES" --active-evidence-directory "$DIR" \
  --proof-window-outage=-32602 --output "$FAULT_CAPTURE"
python3.11 -B integration/tools/acceptance/slipstream_history_window.py \
  --case slipstream-active-history-follow --parser-acceptance-bin "$PARSER_ACCEPTANCE" \
  --sources-file "$SOURCES" --replay-directory "$FAULT_CAPTURE" \
  --expected-capture-sha256 "$FAULT_CAPTURE_SHA256" --proof-window-outage=-32602 --output "$FAULT_REPLAY"
```

使用独立核对的故障采集清单摘要。故障回放须使用录制时的错误码，不能把故障采集当作正常窗口。

故障验收只接受预定的证明窗口拒绝。如果采集期间另有节点能力过期或探测记录缺失，请核对源端和本机负载后重新采集。不能用另一份响应代替缺失的探测记录。 采集清单必须包含 `outage_startup_log_sha256`，回放同时复核 `process-startup/service.log` 的原始字节和事件顺序。缺少摘要的早期故障录制需重新采集。

同一窗口可用静态 WETH/USDC 池和普通 Go 二进制逐块联验报价。输入目录须包含上面的固定 RPC 和状态见证文件、`ticks-witness-Sentio.json.gz` 和 `swap-Sentio.json`。从空目录启动，逐块核对两份回执来源和 Sentio 日志，检查解析器停机拒绝、同盘重启、末块状态以及四个报价视图。动态费率核对限定在本窗口的完整观察环、480 秒边界样本和指定调用者，金额复算限定在当前初始化 tick 区间。

```sh
python3.11 -B integration/tools/acceptance/base_active_follow.py \
  --replay-directory "$DIR" --parser-bin "$GO_PARSER" --router-bin "$ROUTER" --out "$OUT"

python3.11 -B integration/tools/acceptance/base_active_quoter.py \
  --report "$OUT/report.json" --output "$OUT/quoter.json"

python3.11 -B integration/tools/acceptance/base_active_quoter.py \
  --report "$OUT/report.json" --replay "$OUT/quoter.json" --expected-sha256 "$QUOTER_SHA256"
```

第二条命令按区块哈希向 QuickNode 和 PublicNode 调用链上 Quoter，输出独立保存的附录摘要。第三条使用该摘要离线复验。自定义来源时两次均须按相同顺序传入 `--rpc-urls URL_A URL_B`。`parser_operator_overlap` 只列与解析及证明来源的重合。默认 QuickNode 同时参与末块状态见证。该静态窗口不涵盖旧创池回补或动态准入。

在上面的 `base_active_follow.py` 命令后加 `--cross-ticks`，并指定新的输出目录，可复验跨 tick 的报价。每个方向分别按指定输入和指定输出计算到下一个已初始化 tick 的门槛，选取门槛前后各一个最小单位、门槛本身和跨越三个 tick 的大额样本。每个视图 16 份，逐步记录流动性、输入、输出、费用及 Q96 价格。检查限定在归档覆盖的同一个位图字内。

`base_active_quoter.py` 自动识别该报告。版本 2 附录按原区块哈希和调用数据去重，同高重启须得到一致的预期值。每个来源有 48 次金额、终价和计数检查，另有 6 次工厂和池地址检查。合约按 [PoolTicksCounter](https://github.com/aerodrome-finance/slipstream/blob/f8717faaae6e6717db3c8e3850149c01a79c0603/contracts/periphery/libraries/PoolTicksCounter.sol) 计算位图计数，负数除法向零截断。实际跨越的初始化边界数记录在 `tick_math.crossed` 中。校验失败的 `.unverified` 文件只供排查。

使用 `--cross-words` 将静态窗口扩到位图字 -9、-8、-7。先采集缺失的 Tenderly 读取和 Alchemy 存储证明，再按采集输出的 SHA256 离线回放。中断后可用原附录和新输出目录续采。采集只运行解析器，完整验收需执行第二条命令，并按上面的 Quoter 命令复核版本 3 附录。

```sh
python3.11 -B integration/tools/acceptance/base_active_follow.py \
  --replay-directory "$DIR" --parser-bin "$GO_PARSER" --router-bin "$ROUTER" \
  --out "$CAPTURE" --cross-words --capture-word-archive "$WORDS"

python3.11 -B integration/tools/acceptance/base_active_follow.py \
  --replay-directory "$DIR" --parser-bin "$GO_PARSER" --router-bin "$ROUTER" \
  --out "$OUT" --cross-words --word-archive "$WORDS" --word-sha256 "$WORD_SHA256"
```

两侧边界为 -204800 和 -179300。每个方向、每种报价分别检查边界前后一个最小单位、恰好到达边界和进入相邻字的较大金额。完整回放再以单字状态重跑，检查超出覆盖的请求均被拒绝。原末块独立见证仅覆盖中间字，新增相邻字由 Go 解析器按区块状态根验证。

对同一份三字报告追加独立状态核对，使用 QuickNode 和 PublicNode 按高度读取区块头，按固定哈希读取 slot0、流动性、间距和位图，并核对 Multicall 运行码及每个初始化 tick 的十个字段。末块重启复用同一份链上状态，要求重启前后池数据完全相同。离线复验请保留原报告、附录和采集时输出的可信摘要。两家节点也用于 Quoter 比对。

```sh
python3.11 -B integration/tools/acceptance/base_active_word_witness.py \
  --report "$OUT/report.json" --output "$OUT/word-witness.json"

python3.11 -B integration/tools/acceptance/base_active_word_witness.py \
  --report "$OUT/report.json" --replay "$OUT/word-witness.json" --expected-sha256 "$WITNESS_SHA256"
```

将活跃窗口交给首批矩阵时，使用 `launch_parser_windows.py --base-slipstream-active-capture DIR SOURCES_JSON --capture-sha256 DIR SHA256`，并提供本次使用的 `--parser-acceptance-bin` 或候选构建清单。来源文件含数组 `rpc`、`history_rpc`、`witness_rpc` 和字符串 `proof_rpc`，顺序与原采集相同。汇总器从空目录重启正常 owner，从原响应重新检验历史准入、三块状态、三个 Swap、同锚重启和末块独立状态，只给该池记录 Base Slipstream 覆盖。`fixed_slipstream_regression` 继续单列原 `48157125–48157130` 窗口的证明和重启验收。

Go 的历史 OP 与 Beacon 回归夹具可用 `python3.11 -B integration/tools/acceptance/restore_parser_source_fixtures.py` 从固定 Git 提交还原到 Go 测试目录和 integration 源目录。integration 下的 `unit`、`check` 和 `contract-test` 会先执行此步骤。还原使用本地 Git 对象，需要检出历史包含固定提交。发现两份内容不同或同名文件已被修改时停止。旧数据需满足当前原生验证器要求的全部承诺和字段。

使用本机受控区块源和 PostgreSQL、Kafka，可单独验收解析持久化、撤权、同盘恢复、旧主隔离以及两个 Router 消费新主的状态引用。

```sh
python3.11 -B integration/tools/acceptance/reorg_smoke.py --parser-only \
  --output /path/to/parser-faults.json
```

该报告记录本次普通 Go Parser、Rust 夹具进程和 Router 的二进制摘要。演练前后摘要需一致，由汇总器再次核对实际文件。现场 Rust owner 的构建来源、主网 SLO 和物理故障域继续单独验收。

现场采样时，先固定运行产物摘要、配置公开摘要、链的确认层级和获批池范围。逐链读取 `/internal/chains/{chain}/status` 核对当前快照与 ready，辅以 Go 的 `/source-status` 或 Rust 的 `/stream-status` 解释来源和提交水位。Go 的链级状态接口在未就绪时返回 HTTP 200 和 `ready:false`，故障演练应使用响应中的 ready，Rust 未就绪会返回 503。用独立同确认层级的链头校验高度和时间年龄。Solana slot 差直接记录为 slot，块数差取已验证的 block height。

Go Parser 使用 Kafka 时，当前态返回前从 PostgreSQL 核对租约及提交引用，并重新核对本地引用与时间年龄。演练 owner assignment 变化时，直接访问旧实例与新实例各自的接口，分别留存状态和 HTTP 响应。按采样时刻核对控制面 assignment、writer epoch 和 journal 序号。

从经批准的故障或启动事件到首次合格快照及目标范围恢复，用同一采样端的单调时钟计时，并核对旧主隔离、错误 ready 和历史缺口。现场按设计分别提供可用区、独立存储、消息层及控制面的证据，验收采用已批准的分链窗口与新鲜度预算。

### 解析现场状态采样

每次采集固定一条链、一个 Parser 实例和一个独立 RPC。用外部批准的政策 JSON 固定端点、配置、确认层级、池范围及采样预算。生产采样使用 `scope` 为 `FIELD` 的政策，受控场景使用 `LOCAL_CONTROLLED`。现场审批另外核对实际 RPC 运营方、Parser 实例身份和可执行文件摘要。URL 的 SHA-256 以命令中完整 URL 的 UTF-8 字节计算，原 URL 和令牌无需写入政策。

| 政策字段 | 内容 |
|---|---|
| `version`, `scope`, `chain_key`, `genesis_hash`, `confirmation_tag` | 版本 `1`，链键、创世哈希及确认层级。EVM 使用 `latest`、`safe` 或 `finalized`，Solana 使用 `finalized`。 |
| `parser_url_sha256`, `witness_url_sha256`, `config_release`, `config_public_hash` | Parser/Witness URL 摘要及 Parser 配置标识，从可信发布及采样配置获得。 |
| `source_operators` | `FIELD` 政策附外部审批记录。`owner` 填实际在线及备用来源运营方，`owner_hosts` 填其主机，`witness` 填独立 RPC 的运营方标识。 |
| `assignment_version`, `scope_hash`, `adapter_set_hash` | 获批 owner assignment、池范围与适配器摘要。 |
| `sample_count`, `interval_ms`, `max_sample_ms`, `min_qualified_samples` | 采样次数、采样间隔、单次时限与最低合格次数。 |
| `max_state_age_ms`, `max_head_age_ms`, `max_block_lag`, `max_future_skew_ms`, `clock_uncertainty_ms` | 分链批准的状态与见证年龄、落后块数、未来时间容忍值，以及采样端墙钟误差上界。 |

```sh
python3.11 -B integration/tools/acceptance/parser_field_sampler.py collect \
  --policy /path/to/approved-policy.json --policy-sha256 "$approved_policy_sha256" \
  --parser-url "$parser_instance_url" --parser-token-file /path/to/parser-token \
  --parser-tls-ca-file /path/to/parser-ca.pem \
  --parser-tls-cert-file /path/to/sampler-client.pem --parser-tls-key-file /path/to/sampler-client.key \
  --witness-url "$independent_rpc_url" --output /path/to/new-field-capture

python3.11 -B integration/tools/acceptance/parser_field_sampler.py replay \
  --policy /path/to/approved-policy.json --policy-sha256 "$approved_policy_sha256" \
  --capture /path/to/new-field-capture/capture.json --capture-sha256 "$approved_capture_sha256"
```

采集使用与 Parser 服务端证书 SAN 匹配的 HTTPS 地址，客户端证书、私钥和批准的 CA 三项一并提供。见证 RPC 使用独立连接和常规证书验证，Parser 的证书及 Bearer 只用于 Parser 请求。受控回环场景仍可使用显式 HTTP。离线复核只读取已固定摘要的政策和采集记录。

采集目录以私有权限保存 `capture.json` 和 `report.json`。离线入口从原请求、响应、墙钟和单调计时复算报告。每次采样核对初次和复查的 ready 状态、独立头及对应的规范锚点。复查引用同一高度或见证头时，复用已有的独立响应。若复查引用窗口内的另一高度或槽位，原始采样保存该位置的额外独立响应 `anchor_after`。缺少对应见证时，推进的样本记为证据不足。EVM `latest` 和 `safe` 样本最后复读最初的见证头。相同写者和日志序号发布相互冲突的引用时记为错误 ready。独立 `finalized` 头或其可按父哈希直接验证的父块与首次 ready 冲突时，即使复查已恢复或不可用，仍记录这次错误 ready。报告单列合格、错误 ready、未就绪和证据不足。Solana 的槽位差单独展示，实际块差取已见证块的 `blockHeight`。

EVM 水位使用获批 RPC tag。Beacon、Parlia、OP origin 和 Avalanche settlement 的原生终局证据，以及现场接管、独立物理故障域和同一发布来源，分别按阶段门槛验收。

### 首批八链解析常态 SLO

对首批八条链在同一获批 UTC 窗口并行采样。逐链政策仍固定确认层级、状态和见证年龄、落后块数以及最低合格样本数。采样前固定 `version: 1`、`scope: FIELD_PARSER_STEADY_STATE_SLO_PREFLIGHT` 的预先批准文件，包含 `manifest_sha256`、`targets_sha256`、`window` 与 `chains`。`window` 固定整数 `start_unix_ms`、`end_unix_ms` 和 `min_common_overlap_ms`。`chains` 以 `chain_key` 为键，每项固定 `policy_sha256`、`max_sample_gap_ms` 和 `min_common_qualified_samples`。每条链至少安排四次采样，为共同区间两侧留出观测点。

采集本机输入以 `chain_key` 为键，每项填写 `policy`、`parser_url_file`、`witness_url_file`、`parser_token_file`、`parser_tls_ca_file`、`parser_tls_cert_file` 及 `parser_tls_key_file` 路径，`parser_token_file` 可为 `null`。每个 URL 文件只含一行地址，路径相对输入文件解析。启动八个进程前，采集器按逐链样本数量、最小采样间隔、最大间隔和时钟不确定性计算可行区间。各链对齐首次请求，尽量对齐末次请求，并将中间样本均匀安排在两者之间。单调时钟先到时，进程等待 UTC 开窗，并同时遵守两种时钟的截止时间。复验以实际请求和响应的时间计算覆盖。采集目录留存各链原始响应与 `capture-index.json` 摘要。

```sh
python3.11 -B integration/tools/acceptance/parser_field_slo_collect.py \
  --preflight /path/to/approved-preflight.json --preflight-sha256 "$approved_preflight_sha256" \
  --inputs /path/to/local-collect-inputs.json --output /path/to/new-campaign-captures
```

严格封版在每条链的 Linux owner 节点采集，八条链复用同一份预先批准的 UTC 窗口。各节点提供全部八份已固定摘要的 `policy`，只为所选链提供完整的本机输入。其余链可只填写 `policy`。采样进程须能读该 owner PID 的 `/proc` 进程及文件描述符，并通过证书对应的 HTTPS 地址直连 owner。取证需要 TLS 客户端观测的 TCP 四元组与 owner 节点所见一致。

```sh
python3.11 -B integration/tools/acceptance/parser_field_slo_collect.py \
  --preflight /path/to/approved-preflight.json --preflight-sha256 "$approved_preflight_sha256" \
  --inputs /path/to/local-collect-inputs.json --output /path/to/new-chain-capture \
  --chain "$chain_key" --owner-pid "$owner_pid"
```

每次 mTLS 握手后、发送 HTTP 前，采集器以连接的 TCP 四元组核对 owner 进程持有的已连接 socket。每条链用 `parser_runtime_receipt.py capture` 在采样前后固定同一候选、PID 和监听 socket，`--role` 按链填写 `go-parser` 或 `rust-parser`。汇总使用各节点原始 `capture.json`、对应摘要和前后回执。旧集中采样仍可单独复验常态指标，严格封版报告把缺少连接归属的链列在 `missing_parser_socket_binding_chains`。

归档后由现场验收方核对部署、进程前后回执和原始采样，固定 `version: 2` 复验批准。其 `preflight` 填预先批准文件的 `path` 和独立留存的 `sha256`，`captures` 中每条链填 `capture_sha256` 与实例审批的 `approval_sha256`。解析严格封版使用带预先批准文件的 v2。既有 v1 文件可单独复验，其中候选、窗口、逐链政策和采集摘要放在同一个批准文件。

本机输入 JSON 也以 `chain_key` 为键，每项提供 `policy`、`capture`、`approval` 路径和 `runtime_receipts`。后者为 `[文件路径, SHA256]` 数组。相对路径从输入文件所在目录解析，凭据需要的端点仍由采样命令单独提供。

```sh
python3.11 -B integration/tools/acceptance/parser_field_slo.py \
  --approval /path/to/approved-campaign.json --approval-sha256 "$approved_campaign_sha256" \
  --inputs /path/to/field-inputs.json --manifest /path/to/manifest.json
```

复验直接读取原始采样和同一候选的实例回执。每链的完整首样本结束到末样本开始用于计算保守共同区间。只有全程处于共同区间内的样本可计入该区间的合格数、成功比例及采样间隔，时钟误差计入两侧边界。所有尝试继续计入完整采集统计，任一错误 ready 直接失败。报告逐链给出状态年龄、块差、Solana 槽差、状态请求与整次采样耗时的分布。缺链、时间窗不足或采样间隔超限时列为未能证明达标。首批汇总可加 `--field-slo-plan APPROVAL SHA256 INPUTS`，并使用同一候选清单和摘要。严格封版还逐链对照现场已验的主备拓扑，SLO 政策须涵盖这两家来源的运营方，见证运营方及其 URL 摘要均须独立于两条来源。常态采样结果单列为 `mainnet_steady_state_slo`，全面运行 SLO 另需实际恢复、资源负载、日志压力和独立故障域证据。

### 同一候选的现场接管复验

副本独立放置使用现场接管 v2 用例已有的 `placement` 输入，并增加 `replica_placement` 批准摘要。复验对同一事件读取 Parser 主备的实际 KV 挂载、两台 Router 各自的 mTLS 消费原件，以及每台 Router 的 Linux 采样前后回执。Linux 回执在有主机 PID 和 cgroup 视图的节点上用 `parser_runtime_receipt.py capture --role dex-router --kubernetes-container` 采集。两份 Kubernetes 快照各用 `parser_kubernetes_placement.py --router-instance first NAMESPACE POD CONTAINER --router-instance second NAMESPACE POD CONTAINER` 读取。

用 `parser_field_release.py takeover --replica-placement APPROVAL SHA256` 纳入这个验收。批准使用 `scope: FIELD_PARSER_ROUTER_REPLICA_PLACEMENT_APPROVAL`，绑定候选清单、接管采样、事件、nonce、Parser 放置批准和第一台 Router 批准。以 `{path, sha256}` 固定第二台 Router 批准、采样前后两份 Kubernetes 快照及独立 Provider Node 清单。Node 原件使用 `INDEPENDENT_ROUTER_NODE_INVENTORY`，逐台记录 `provider_id`、`host_id`、`region`、`zone` 和 `zone_id`。两台 Router 必须用各自进程和容器读到同一物理 Topic UUID 和三个已提交检查点。首批八条链全部通过才关闭副本放置待验项。

同一集群的 Parser 与 Router 可以在同一节点运行。对两份清单中重复出现的节点，核对 Kubernetes 节点身份、云实例、内核启动标识、物理主机和可用区。若同一实例在两份清单中分属不同可用区，需核查采集时间和提供商记录，再复验故障期间的副本放置。

#### Kafka 与 PostgreSQL 恢复原件

现场接管 v2 用例可分别增加 `kafka_recovery` 和 `postgres_recovery` 的批准摘要，输入中使用同名路径字段。单独复验时，给 `parser_field_release.py takeover` 增加 `--kafka-recovery APPROVAL SHA256` 或 `--postgres-recovery APPROVAL SHA256`，并保留同次获批的 Writer 检查点、日志区间和 Router 原件。

Kafka 采集使用具备只读 Metadata、DescribeConfigs 和 DescribeQuorum 权限的 TLS 接入。配置固定物理 Topic UUID，控制器需通过原生 DescribeQuorum v2 提供实际 voter 地址。私网 IPv4 地址或 EC2 原件中的规范私有 DNS 名称可用于核对实例身份。

```sh
source-evidence --observe-parser-kafka-topology --config OBSERVER.json \
  --chain CHAIN --event-id EVENT --nonce NONCE --controller-listener CONTROLLER --out NEW.json
```

在获批可用区演练的 `before`、`held_open`、`held_close` 和 `resumed` 四个观测点留存采集结果。Kafka 批准使用 `FIELD_PARSER_KAFKA_KRAFT_RECOVERY`，其各阶段分别固定 `topology` 和 `ec2_placement` 原件的路径及 SHA-256。放置原件为同次事件的 `EC2_KAFKA_NODE_PLACEMENT`，包含独立观察的 `describe_instances`、`describe_subnets` 和观测时间。复验核对 broker 与 voter 的独立物理域、两类领导权变化、隔离期间的提交和恢复后的追平。

PostgreSQL 观察者使用权限限定为读的账号，并把直连 PostgreSQL 实例的 `sslmode=verify-full` URI 放在独立 DSN 文件。采集会记录规范 `host:port` 的摘要、服务器监听地址摘要和固定的原生 SELECT 结果。

```sh
python3.13 -B integration/tools/acceptance/parser_field_postgres_collect.py \
  --dsn-file OBSERVER.dsn --chain CHAIN --event-id EVENT --nonce NONCE --out NEW.json
```

PostgreSQL 批准使用 `FIELD_PARSER_POSTGRES_RECOVERY`，固定独立端点清单、提升观测、原生 timeline 历史和隔离恢复原件。提升观测覆盖主备切换前后及下一次持久提交。备份恢复需保留原始备份清单、归档重放的 UTC JSON 日志、独立网络隔离原件及只读暂停后的采集结果。采集命令不启动提升或恢复。两种依赖各自要求首批八条链的合格现场证据，缺项按链报告。

正常 Go 和 Rust owner 的 PostgreSQL DSN 使用能跟随主库切换的可写端点，生产连接继续校验证书和客户端身份。租约、当前快照和发布权限查询同时核对这一 SQL 会话仍可写。检测到只读会话时，本次校验失败或已发送的写入返回原错误，后续独立操作可另取或重新建立可写连接。故障取证器可建立只读观察连接，并按各自的证据要求核对写者、数据库角色和 Kafka 位置。

#### 进程退出、磁盘错误和归档物理域

现场接管 v2 的故障模式可使用 `process_exit` 或 `local_disk_fault`。两者都要求实际主备放置、Writer v2 持久提交区间和 Router 消费原件。单独复验时使用 `parser_field_release.py takeover --process-exit APPROVAL SHA256` 或 `--local-disk-fault APPROVAL SHA256`。封版按 Go 和 Rust 两类 owner 分别核对真正退出和写入故障。

`parser_terminal_fault_receipt.py` 使用已有 `--armed` 文件及摘要，通过 `observe-exit` 绑定候选进程并观察 pidfd 终止边沿。旧节点的复返状态与另一进程关联，并核对新主推进及旧主拒权。磁盘观测用 `observe-disk` 核对已批准的实际 KV 挂载，用 `observe-kernel` 留存同一磁盘代次的原生块写入或刷盘错误。受控复验使用前后挂载、设备和内核原件。 [Linux pidfd 语义](https://man7.org/linux/man-pages/man2/pidfd_open.2.html)

独立归档复验使用 `--archive-recovery`。批准文件使用 v2，包含 `provider`。每次读取都须对应独立批准的 CloudTrail `GetObject` 数据事件和版本化 `HeadObject` 原件。复验还会核对存储类别、物理 Topic UUID 和隔离窗口。只有八链均具有同一候选构建的独立归档证据才关闭该门槛。 [S3 对象数据事件](https://docs.aws.amazon.com/AmazonS3/latest/userguide/cloudtrail-request-identification.html) · [GetObject 版本与摘要](https://docs.aws.amazon.com/AmazonS3/latest/API/API_GetObject.html)

Router 的恢复回执版本与批准文件版本分开。单文件回执 v2 的 `object_reads` 包含 `manifest`、`payload`。分片回执 v3 则包含 `manifest` 和从 `shard_0000` 开始连续编号的所有分片。批准文件的 `provider.objects` 使用相同键名。清单的 `shard_sha256` 以逗号按顺序列出每片的 SHA-256，对象名依次为 `bootstrap-0000.pb`、`bootstrap-0001.pb` 等。每片为 1 MiB，末片按剩余长度核对。目录名仍使用完整载荷的 SHA-256。旧清单未列出分片时，继续读取 `bootstrap.pb`。

现场使用启用版本控制的区域 S3 bucket。归档网关以批准的 IAM role 读取指定版本，逐对象透传 S3 版本和请求标识。保留相应 CloudTrail 原始 `Records`。独立观测方用 `head-object --expected-bucket-owner ... --version-id ... --checksum-mode ENABLED` 固定每个对象同一版本的完整 SHA-256 响应。若数据恢复成功但读取标识不全，Router 返回 v1 回执，只能复验恢复过程，无法证明独立归档所在的故障域。 [HeadObject 响应](https://docs.aws.amazon.com/AmazonS3/latest/API/API_HeadObject.html)

首批汇总可加 `--field-operational-plan APPROVAL SHA256 INPUTS`，同时提供候选构建清单和独立摘要。批准文件的 `scope` 为 `FIELD_PARSER_OPERATIONAL_TAKEOVER_CAMPAIGN`，并固定 `manifest_sha256`、`targets_sha256`、`window` 和 `cases`。`window` 使用 UTC 毫秒整数 `start_unix_ms`、`end_unix_ms`。每个用例固定 `chain_key`、`event_id`、`mode`、`max_handoff_ms`、`max_router_recovery_ms` 和 `pins`。`version: 2` 用例还须固定 `max_parser_recovery_ms`，从演练就绪信号计至首次合格 Parser 响应结束。`max_handoff_ms` 覆盖故障保持、恢复、旧主拒绝和后续新主观测，因此可以分别验收恢复速度与完整演练时长。`process_fault`、`ec2_node_fault` 和 `ebs_volume_fault` 仍可使用 v1，`zone_fault` 使用 v2。

`pins` 固定 `policy`、`capture`、`approval`、`writer_checkpoints`、`writer_journal_interval`、`router_consumption` 和同名 `mode` 证据的 SHA-256。EC2、EBS 和可用区用例另固定 `placement` 摘要。本机输入以相同用例名为键，提供上述原始文件的路径，另外填 `old_policy`、`new_policy` 和 `runtime_receipts`，后者为 `[路径, SHA256]` 数组。相对路径从输入文件所在目录解析。采集现场使用同一候选的取证入口，离线复验从原始记录核对进程、故障动作、旧主拒绝、Kafka 写入推进和 Router 实际读取的原生 topic UUID。缺少获批用例的输入、恢复观测不足或超过获批上界时，验收返回非零。结果中的 `operational_takeover_slo` 覆盖获批用例实际采到的区间。完整运行 SLO 另需覆盖设计规定的故障类型及幸存服务容量。

可用区用例还可批准 `capacity` 的独立摘要，并在本机输入中提供同名批准文件路径。结果逐案报告 `isolated_workload_capacity`。批准后，该项的失败或证据不足也使本用例无法通过。

同一用例批准 `capacity` 后还可固定 `dependencies` 的独立摘要及对应文件路径。报告以 `isolated_dependency_observation` 给出该负载窗口内的 Kafka 和 PostgreSQL 证据。

### 现场进程发布来源复验

在 Linux 上从同一份已批准的 release 候选清单分别采集 `go-parser`、`rust-parser` 和 `dex-router` 的运行证据。对演练涉及的各实例重复采集。使用进程实际绑定的地址和端口。通配监听按内核记录使用 `0.0.0.0` 或 `::`。采集账号需要在目标 PID 可见的 `/proc` 中读取该进程的可执行文件和文件描述符。容器内运行时使用目标 PID 命名空间中可见的 PID。

```sh
python3.11 -B integration/tools/acceptance/parser_runtime_receipt.py \
  --manifest /path/to/manifest.json --manifest-sha256 "$approved_manifest_sha256" \
  capture --role go-parser --pid "$parser_pid" --address "$bind_ip" --port "$bind_port" \
  > /path/to/go-parser-runtime.json

python3.11 -B integration/tools/acceptance/parser_runtime_receipt.py \
  --manifest /path/to/manifest.json --manifest-sha256 "$approved_manifest_sha256" \
  verify --receipt /path/to/go-parser-runtime.json --receipt-sha256 "$approved_runtime_sha256"
```

采集器核对目标进程实际持有的 TCP 监听套接字，并从内核指向的已运行文件计算摘要。散列前后复核进程启动标记、PID 与网络命名空间、套接字与文件身份。回执记录观察时间区间、文件摘要及大小，并绑定候选构建提交、角色和清单摘要。离线核对所用的两个摘要由可信验收渠道独立提供。

现场验收还需将观察区间与采样时序对齐，核对实例、环境配置发布、进程与获批直连地址的对应关系，并保留现场接管和主网 SLO 证据。网络代理、多进程共享套接字及物理故障域由现场记录核对。

### 将现场采样绑定到候选构建

新版 HTTPS 采样保留每次 Parser 请求实际连接的服务端叶证书 SHA-256 及对端 IP、端口。先采进程回执，再运行现场采样，采样结束后复采同一进程和监听。若演练重启实例，给实际有 HTTP 响应的每段进程生命周期保留前后回执。比对使用采样政策批准的时钟误差。采样机器与实例的时钟都应满足该误差。

验收人用独立渠道确认 TLS 私钥归属、获批准的直连端点、进程及监听的映射。双栈通配监听还需确认地址族映射。批准文件包含 `version` 为 `1`、原始 `capture_sha256`、`manifest_sha256` 和 `instances`。普通采样的 `instances` 只含 `parser`，接管采样包含 `old` 和 `new`。各实例对应一组或多组互不重叠的观测区间，每组包含 `tls_peer_sha256`、`tls_peer_ip`、整数 `tls_peer_port`、`before_sha256` 和 `after_sha256`。回执摘要和批准文件摘要从可信渠道提供。接管中两侧使用不同实例、监听和 TLS 证书。

```sh
python3.11 -B integration/tools/acceptance/parser_field_release.py sample \
  --policy /path/to/field-policy.json --policy-sha256 "$approved_policy_sha256" \
  --capture /path/to/capture.json --capture-sha256 "$approved_capture_sha256" \
  --manifest /path/to/manifest.json --manifest-sha256 "$approved_manifest_sha256" \
  --approval /path/to/instance-approval.json --approval-sha256 "$approved_binding_sha256" \
  --runtime-receipt /path/to/before.json "$approved_before_sha256" \
  --runtime-receipt /path/to/after.json "$approved_after_sha256"
```

接管复验改用 `takeover`，传入获批的接管政策和 `--old-policy`、`--new-policy`，并重复 `--runtime-receipt` 提供两侧全部回执。工具从原始采样重算结论，并要求每次 Parser HTTP 响应的完整请求区间被对应进程点验覆盖，含旧主恢复后的拒绝响应。命令退出 `0` 表示现场响应与获批候选构建绑定成功。报告保留原始采样或接管结论，实际故障执行、持续运行、写入记录及独立物理故障域仍按现场验收核对。已有采集可沿用原回放入口，新构建绑定需要包含 TLS 对端字段的原始采样。

### 现场接管的已提交检查点

在现场采样窗口内，为两侧各留一份完整 `snapshot_ref`。旧侧在故障确认前取证，新侧在故障确认后且采样结束前取证。观察器用独立只读 PostgreSQL 身份在实际主库核对 holder、租约水位和 `xone.chain_journal_binding`，用只读 Kafka 身份从批准的 topic 读取 `read_committed` Unit。读取前后均复核同一租约、完整提交及物理 Topic UUID。观察配置使用 `version` 为 `1`、`postgres_dsn_file`、`timeout_ms` 和 `kafka`。Kafka 配置包含 `brokers`、`topic`、可选 `expected_topic_id`、`security_protocol`、TLS 文件和 `max_payload_bytes`、`max_tail_records`。生产使用 mTLS 及只读 ACL。旧回执保留复验能力，主库与持久 Topic 绑定按本轮观察器重新采集。

```sh
source-evidence --observe-parser-checkpoint --config /path/to/observer.json \
  --reference /path/to/snapshot-ref.json --out /path/to/checkpoint.json
```

输出固定实际 holder 与 topic 名称的摘要、topic ID、完整快照引用、物理 offset、规范 Unit 的摘要和观察时间区间。为 `parser_field_release.py takeover` 加 `--writer-checkpoints APPROVAL SHA256`。批准 JSON 固定 `version`、`capture_sha256`、`manifest_sha256`、`event_id`、`nonce`、`topic_id`、`topic_sha256`、观测距离预算 `max_sample_distance_ms` 和检查点观察器的时钟误差 `observer_clock_uncertainty_ms`。`instances` 含 `old`、`new`，分别给出可信映射到已绑定实例的 `holder_sha256`、检查点文件的 `path` 和 `sha256`。相对路径从批准文件所在目录解析。结果单列两次已提交检查点和对应 STATUS 样本。

#### 复验检查点之间的 Kafka 提交

等旧实例重新可达且拒绝服务的观测完成后，用同一只读观察配置归档两份检查点之间的 Kafka 提交。两份检查点均须仍在原 topic 的 `read_committed` 水位内。

```sh
source-evidence --observe-parser-journal --config /path/to/observer.json \
  --old-checkpoint /path/to/old-checkpoint.json --new-checkpoint /path/to/new-checkpoint.json \
  --out /path/to/writer-journal-interval.json --units-out /path/to/new-journal-units
```

归档从旧侧 BEGIN 起读到新侧 COMMIT 为止，保留原检查点摘要、每个完整 Unit 的物理 offset、规范摘要、完整快照引用，以及 Kafka 事务记录上的 producer ID 和 epoch。验收方从可信渠道固定归档摘要，再为 `parser_field_release.py takeover` 同时传 `--writer-checkpoints APPROVAL SHA256` 和 `--writer-journal-interval APPROVAL SHA256`。区间批准目录下的 JSON 固定 `version` 为 `1`、`capture_sha256`、`manifest_sha256`、`event_id`、`nonce`、`observer_clock_uncertainty_ms`、`max_archive_delay_ms` 和含 `path`、`sha256` 的 `interval`。检查点和区间观察器均须满足批准的时钟误差。归档必须晚于旧主恢复后的拒绝响应，并在现场采样结束后规定的时限内完成。

严格封版使用区间批准 `version: 2`，另填 `units_directory` 为相对批准文件的目录。`--units-out` 产生 v3 区间，保留逐序号的已提交规范 protobuf 和每条 Kafka COMMIT 帧提供的 `commit_payload_sha256`。采集核对同一 Unit 的 Kafka 事务边界。接管复验从候选清单定位 `go-source-evidence`，也可用 `--source-evidence-bin` 提供同一摘要的可执行文件。该工具离线重算原件摘要、完整引用、类型和块连续性，并将结果与批准的区间、物理游标和 Topic UUID 核对。没有原始 COMMIT 摘要的 v1、v2 区间可继续用批准 v1 复验，严格封版会在 `missing_raw_journal_unit_cases` 列出相应演练。

区间验收核对连续逻辑序号、物理顺序、同范围的规范状态和一次写者切换。各写者的事务 producer 身份在区间内保持一致，沿用同一 producer ID 时 Kafka producer epoch 必须增加。证据覆盖两份已绑定检查点之间的提交。新检查点之后的持续写入、实际故障执行和独立物理故障域按对应现场证据验收。

#### 复验旧主恢复后的持续提交

接管政策 `version: 2` 增加 `post_return_samples`。旧主恢复探测移到最后这组样本之前，采样器核对旧主停止提供状态后，写出 `returned-qualified.json` 标明首个合格的新主样本。接管 RTO 上界取读隔离和恢复后首个合格样本的结束时间，后续持久提交仍在同一次原始采样中验证。

保留原 `old` 和 `new` 两侧检查点。拿到恢复后的采样标记后，读取新主 `/status` 的精确 `snapshot_ref`，以 `source-evidence --observe-parser-checkpoint --require-tail-tip` 取得 `recovered`。观察器在 PostgreSQL holder 复核之间核对该 Unit 确为本次 Kafka `read_committed` 扫描的尾端，产出 v2 回执。继续采样直至新主发布更高的块或 Bank，再用同一选项取得 `continued`。这两份 v2 回执须分别对应旧主恢复后的不同合格样本和同一新主 holder。`recovered` 可以是首次接管时的同一 Unit，回执须重新点验。采集窗口要容纳两个独立点验和新链状态推进。

检查点批准改用 `version: 2`，`instances` 包含 `old`、`new`、`recovered` 和 `continued`。区间采集命令使用 `--old-checkpoint` 和 `--new-checkpoint`，分别传旧主和 `continued` 的回执，附上 `--units-out` 取得 v3 区间归档。四个检查点均须精确对应归档内的 Unit。恢复后每个 Unit 均须推进规范块或 Bank，同一写者持续使用同一个事务 producer 身份。Go 普通 EVM 提交核对父块，Avalanche 的多块结算用原生 Unit 的首块连接前一提交。Solana 的直系 finalized Bank 可通过 `ONLINE_BASELINE_COMMIT` 推进，要求父 Bank 和代际相符。`writer_journal_verified` 证明本次接管窗口内截至 `continued` 的顺序与持续写入。独立故障域由现场证据核对。

### 解析接管状态复验

主备 Parser 使用各自的直连端点和采样政策，并使用共同的独立 RPC。两份政策的链、确认层级、assignment、池范围、适配器和采样计划应一致。接管政策包含 `version: 1`、`scope`、`event_id`、两份政策的 `old_policy_sha256` 和 `new_policy_sha256`，以及 `max_takeover_ms`。下方直连采样用于受控本地和既有结果复验。现场严格封版使用本节的节点观察器及 v2 接管政策。

```sh
python3.11 -B integration/tools/acceptance/parser_field_takeover.py collect \
  --policy /path/to/takeover-policy.json --policy-sha256 "$approved_takeover_policy_sha256" \
  --old-policy /path/to/old-policy.json --new-policy /path/to/new-policy.json \
  --old-parser-url "$old_parser_instance_url" --old-token-file /path/to/old-token \
  --old-parser-tls-ca-file /path/to/old-ca.pem \
  --old-parser-tls-cert-file /path/to/old-client.pem --old-parser-tls-key-file /path/to/old-client.key \
  --new-parser-url "$new_parser_instance_url" --new-token-file /path/to/new-token \
  --new-parser-tls-ca-file /path/to/new-ca.pem \
  --new-parser-tls-cert-file /path/to/new-client.pem --new-parser-tls-key-file /path/to/new-client.key \
  --witness-url "$independent_rpc_url" --output /path/to/new-takeover-capture

python3.11 -B integration/tools/acceptance/parser_field_takeover.py replay \
  --policy /path/to/takeover-policy.json --policy-sha256 "$approved_takeover_policy_sha256" \
  --old-policy /path/to/old-policy.json --new-policy /path/to/new-policy.json \
  --capture /path/to/new-takeover-capture/capture.json --capture-sha256 "$approved_capture_sha256"
```

现场严格取证时，在主备的 Linux 节点分别用 `parser_field_takeover_observer.py` 直连当地 Parser。各节点的已验证执行方式将标准输入和输出接到协调器。每个命令文件是一组 JSON 字符串，按顺序填写执行器、观察器和它的参数。URL、凭据和 TLS 文件在各自节点读取。

```sh
python3.11 -B integration/tools/acceptance/parser_field_takeover_observer.py \
  --role old --policy /path/to/old-policy.json --policy-sha256 "$approved_old_policy_sha256" \
  --parser-url-file /path/to/parser-url --witness-url-file /path/to/witness-url \
  --parser-token-file /path/to/parser-token --parser-tls-ca-file /path/to/ca.pem \
  --parser-tls-cert-file /path/to/collector.pem --parser-tls-key-file /path/to/collector.key \
  --owner-pid-file /path/to/parser.pid
```

`new` 侧使用相同接口和对应政策。PID 文件初始写入正整数 PID，观察器须能读取该进程的 `/proc` 和 socket 描述符。文件暂时缺失时观察器可沿用最后已知 PID，重启后以原子替换写入新进程 PID。观察器在发送 HTTP 前逐连接核验进程。旧进程和重启后的进程分别使用各自的前后回执复验。

```sh
python3.11 -B integration/tools/acceptance/parser_field_takeover.py collect \
  --policy /path/to/takeover-policy.json --policy-sha256 "$approved_takeover_policy_sha256" \
  --old-policy /path/to/old-policy.json --new-policy /path/to/new-policy.json \
  --old-observer-command /path/to/old-command.json --new-observer-command /path/to/new-command.json \
  --output /path/to/new-takeover-capture
```

协调器用已批准的时钟误差校准节点单调计时，并核对每组采样位于该请求的发出和收回之间。分布式采集保留原始响应、UTC、TLS 及 socket 归属，将相对计时转换到协调器时钟，并将批准的误差计入恢复上界。封版汇总在 `missing_parser_socket_binding_cases` 列出缺少主备连接归属的演练。

整节点故障可能同时中断旧主和它的观察器。协调器能直连旧主私有地址时，可在上述命令增加 `--probe-old-owner`。故障前先通过旧主已验证响应的实际 IP 和端口记录一次成功 TCP 连接，再启动演练。观察器失联后只对同一地址做限时 TCP 检查，凭据留在节点观察器。`capture.json` 的 v3 `old_reachability` 保留故障前的 TCP 原件和每次确认不可达的采样位置。已批准的物理故障与日志证据继续独立取证。

旧主地址可连时，协调器重新启动观察器，核对原端点和政策，再校时并继续采样。此时观察器仍不可用会中止该次采集并给出原因。旧主返场仍须取得实际存活和拒绝状态读取的 HTTPS 响应，并用返场后的进程回执复验。

旧实例合格且备用实例未就绪后，采样器原子写入 `armed.json`。已批准的演练操作等待该文件后执行故障，并在该目录原子写入 `fault-ack.json`，保留 `version`、`event_id` 和本次 `nonce`，加入原始执行凭据的 `fault_evidence_sha256`。恢复旧实例后，采样核对其可达且拒绝状态、基线及 Bootstrap，再核对新实例合格。超时单列为不可达。首次合格和完整读接管分别报告从 `armed` 时刻起算的保守上界。

现场验收须从可信渠道核对故障与恢复凭据、实例与发布来源、PostgreSQL holder、Kafka 已提交日志及独立物理故障域。`FIELD` 报告保留 `serving_observation_verdict`，外部执行凭据待核对时整体结论为 `INCONCLUSIVE`。

#### 核对 Linux 旧主暂停与恢复

对获批的进程暂停演练，在旧实例所在的 Linux 主机和运行时回执使用的同一 `/proc` 视图采样。采样器通过候选执行文件、进程启动时间、PID 和网络命名空间及监听 socket 识别实例。它读取两遍线程组状态，暂停样本要求每个线程均处于内核 `T` 且两遍线程身份一致。演练操作员负责执行暂停和恢复。

```sh
python3.11 -B integration/tools/acceptance/parser_fault_receipt.py \
  --manifest /path/to/manifest.json --manifest-sha256 "$approved_manifest_sha256" \
  --armed /path/to/capture/armed.json --armed-sha256 "$armed_sha256" \
  --role go-parser --pid "$old_pid" --address "$old_bind_address" --port "$old_port" \
  --state STOPPED > /path/to/stopped.json
```

保留四份原始回执。`before` 在演练 armed 后暂停前取 `RUNNING`，`stopped` 在确认暂停后取 `STOPPED`，其原始文件摘要写入 `fault-ack.json`。采样器在故障 ACK 后首次观测到完整合格的新主样本时写出 `new-qualified.json`，操作员用其事件与 nonce 确认本次采集，再取 `held` 的 `STOPPED`。恢复后取 `resumed` 的 `RUNNING`，须早于采样器对旧主的最后一轮恢复探测。采样时长应给四次点验及跨主机时钟误差留出余量。最终复验从原始样本重算该时序。

复验给 `parser_field_release.py takeover` 加 `--process-fault APPROVAL SHA256`。批准文件包含 `version` 为 `1`、`capture_sha256`、`manifest_sha256`、`event_id`、`nonce`、`observer_clock_uncertainty_ms` 和 `phases`。`phases` 的 `before`、`stopped`、`held` 和 `resumed` 各含原始文件 `path` 与 `sha256`。从独立可信渠道固定审批和回执摘要。工具核对整个过程属于同一获批旧实例及监听段，并用原始 STATUS 和独立链见证的采样时序校验接管。结果证明四次观察中的 Linux 线程状态及恢复后的读取拒绝。连续暂停证明、独立磁盘、节点与可用区故障及完整现场接管继续按各自证据验收。

#### 点验 Parser 的节点与卷放置

对 Kubernetes 的 CSI 文件系统卷，从明确指定的只读上下文采集已调度 Pod、Node、绑定的 PVC 与 PV，以及同一节点上已附加的 VolumeAttachment。采集两次并比较所选资源身份和版本。第一份快照放在现场采样前，包含旧主与备用实例；第二份放在现场采样后，只核对接管存活的新主。采集回执仅留存核验所需的部署字段。 [Kubernetes 卷文档](https://kubernetes.io/docs/concepts/storage/volumes/) · [Node API](https://kubernetes.io/docs/reference/kubernetes-api/core/node-v1/)

```sh
python3.11 -B integration/tools/acceptance/parser_kubernetes_placement.py \
  --context "$approved_context" --cluster-id "$approved_cluster_id" \
  --instance old "$namespace" "$old_pod" "$container" "$state_mount" \
  --instance new "$namespace" "$new_pod" "$container" "$state_mount" > /path/to/placement-before.json
```

第二份放置回执只传 `--instance new`。另由基础设施验收方读取可信提供方的节点、可用区、磁盘与附加关系，独立固定投影的摘要。投影为 `version: 1`、`scope: INDEPENDENT_PARSER_INFRASTRUCTURE`、`cluster_id`、`observation_unix_ns`、两个 `nodes` 和两个 `volumes`。每个节点给出 `provider_id`、`host_id`、`region`、`zone`、物理可用区标识 `zone_id`；每个卷给出 `csi_driver`、`volume_handle`、`disk_id`、`storage_domain`、当前接入的 `provider_id`、`region`、`zone` 和 `zone_id`。两个别名对应同一计算实例、磁盘、可用区或后端存储故障域时，独立性复验失败。

使用同一候选清单和 Linux 运行时身份，在现场采样前对两侧各点验一次已获批的状态目录。采集器从目标进程根路径只读打开目录，核对实际挂载 ID、设备与可写状态。现场使用可看见容器 ID 的主机侧 PID 和 cgroup 视图，并将该 ID 映射到 Kubernetes 的容器状态。

```sh
python3.11 -B integration/tools/acceptance/parser_storage_receipt.py \
  --manifest /path/to/manifest.json --manifest-sha256 "$approved_manifest_sha256" \
  --role go-parser --pid "$parser_pid" --address "$parser_bind_address" --port "$parser_port" \
  --state-path "$approved_state_path" > /path/to/parser-state-mount.json
```

为 `parser_field_release.py takeover` 附加 `--placement APPROVAL SHA256`。批准文件以 `version: 1` 固定 `manifest_sha256`、`capture_sha256`、`event_id`、`nonce`、`cluster_id`、`max_inventory_age_ms`、`observer_clock_uncertainty_ms` 和 `instances`，其中 `old` 与 `new` 各给出 `pod_uid`、`state_path`。`pre`、`survivor`、`infrastructure` 和 `mounts.old`、`mounts.new` 分别填相关回执的 `path` 和 `sha256`。集群身份与状态目录由部署验收方独立核对。放置结论覆盖开场时的旧主及从开场至结束留在同一运行实例的接管新主。实际 KV 文件对该卷的使用、获批磁盘或节点或可用区故障，以及 Kafka、PostgreSQL、RPC 和归档的剩余容量，仍须各自取证。

#### 核验 EC2 节点停启

现场接管可为一个获批的 EC2 节点停启事件传入 `--ec2-node-fault APPROVAL SHA256`。此模式需要 `--placement` 的 v2 点验和含旧主返回后持续提交的 `--writer-journal-interval`。审批由独立验收方固定，包含 `version` 为 `1`、`scope` 为 `FIELD_EC2_NODE_STOP_START`、候选及采集摘要、放置及 journal 批准摘要、链和集群身份、事件 ID、nonce、AWS 账户及观察时钟误差。一次采集只使用一种故障 ACK。 [EC2 实例状态](https://docs.aws.amazon.com/AWSEC2/latest/APIReference/API_InstanceState.html) · [CloudTrail 原始事件](https://docs.aws.amazon.com/awscloudtrail/latest/userguide/cloudtrail-log-file-examples.html)

`phases` 为 `before`、`stopped`、`held`、`resumed` 各固定一份 `path` 和 `sha256`。节点故障域之外的观察方用 `AWS_EC2_DESCRIBE_INSTANCES` 封装原始 `DescribeInstances` 响应，记录 `version`、`event_id`、`nonce`、`observation_unix_ns` 和 `response`。`stopped` 文件的摘要必须与采样 ACK 相同。两台实例都要包含在响应内。使用已分配给实例网络接口的 IPv4，将最早的新主合格响应及旧主返回后的已认证拒绝绑定到对应实例。旧主还须提供与停机前不同的 Linux boot ID。 [DescribeInstances 响应格式](https://docs.aws.amazon.com/cli/latest/reference/ec2/describe-instances.html)

`audit` 固定覆盖四次观察的独立 AWS 管理事件导出，封装为 `AWS_CLOUDTRAIL_MANAGEMENT_AUDIT`，包含 `version`、`event_id`、`nonce`、`covered_unix_ns` 和原始 `response.Records`。验收方确认导出的服务、账户、区域、时段及完整性。复验要求同一目标的一次跳过 OS 关机的 `StopInstances` 和一次 `StartInstances`，分别核对已停止、接管后仍停止及恢复运行的实际观察。通过后报告 `node_fault_execution_verified`，磁盘、可用区和存活服务余量仍有各自的现场验收。 [StopInstances](https://docs.aws.amazon.com/AWSEC2/latest/APIReference/API_StopInstances.html) · [CloudTrail 时间及响应字段](https://docs.aws.amazon.com/awscloudtrail/latest/userguide/cloudtrail-event-reference-record-contents.html)

#### 核验 EBS 数据卷摘除和复挂

现场接管可为一个获批的 EBS 数据卷摘除事件传入 `--ebs-volume-fault APPROVAL SHA256`。该模式核验独立留存的材料。放置批准仍使用 `version: 2`，三份 Linux 挂载回执都用 `--chain-key "$chain_key" --ebs-nvme` 采集为 v3。Linux 采集从实际持有链 KV 锁的设备读取底层 NVMe 卷 ID，放置复验将其与各自 `ebs.csi.aws.com` 的 PV 卷标识匹配。支持直接 NVMe 设备及其直接分区。另须传入含旧主返回后持续提交的 `--writer-journal-interval`。 [EBS NVMe 卷映射](https://docs.aws.amazon.com/ebs/latest/userguide/identify-nvme-ebs-device.html)

独立批准沿用 EC2 节点停启审批字段，`scope` 为 `FIELD_EBS_VOLUME_DETACH_ATTACH`。`phases` 的 `before`、`detached`、`held`、`resumed` 各包含 `instances` 和 `volumes` 两个 `{path, sha256}`。观察方分别用 `AWS_EC2_DESCRIBE_INSTANCES` 和 `AWS_EC2_DESCRIBE_VOLUMES` 封装两台实际实例和两个实际卷的原始响应，带上 `version: 1`、`event_id`、`nonce`、`observation_unix_ns` 和 `response`。采集 ACK 绑定 `detached.volumes` 原件的摘要。`audit` 固定完整的 AWS 管理事件导出，覆盖四次观察、旧主返回和新主后续采样。 [DescribeVolumes 原始字段](https://docs.aws.amazon.com/cli/latest/reference/ec2/describe-volumes.html) · [CloudTrail 事件样例](https://docs.aws.amazon.com/ebs/latest/userguide/ebs-cloud-watch-events.html#detach-volume)

两台实例的观察状态均须为运行中，且各自的 EBS 根卷与 Parser 数据卷分离。旧数据卷必须在 ACK 前观测为 `available` 且无附加，备主首次合格后复核仍保持该状态。待卷复挂至原实例和设备后，旧主须从同一 Linux boot 提供已认证的拒绝响应，新主继续提交。新主卷的实例、附加设备和附加时间须保持一致。CloudTrail 核对同一旧卷的一次 `DetachVolume` 和一次 `AttachVolume`，并检查两侧的额外卷和节点生命周期操作。通过时报告 `volume_fault_execution_verified`。磁盘 I/O 故障、可用区故障、幸存服务容量和完整现场接管结论分别取证。 [DetachVolume API](https://docs.aws.amazon.com/AWSEC2/latest/APIReference/API_DetachVolume.html) · [AttachVolume API](https://docs.aws.amazon.com/AWSEC2/latest/APIReference/API_AttachVolume.html)

#### 核验工作负载 VPC 内的可用区网络隔离

通过 `parser_field_release.py takeover --zone-fault APPROVAL SHA256` 复验获批 AWS FIS 实验的留存材料。核验单账户实际完成的 `aws:network:disrupt-connectivity`，动作参数 `scope` 为 `all`。原件可使用 AWS CLI v2 的 ISO 时间或 API 的 epoch 秒时间戳。使用 `--placement` 的 v2 点验和包含旧主返回后持续提交的 `--writer-journal-interval`。独立批准固定 `version: 1`、`scope: FIELD_AWS_FIS_AZ_NETWORK_ISOLATION`、`manifest_sha256`、`capture_sha256`、`placement_approval_sha256`、`writer_journal_approval_sha256`、`event_id`、`nonce`、`chain_key`、`cluster_id`、`account_id` 和 `observer_clock_uncertainty_ms`，以及 `vpc_id`、`experiment_arn` 和 `action_name`。结果按 AWS 可用区 ID 和实际 Parser 私有地址绑定两侧实例。 [FIS GetExperiment](https://docs.aws.amazon.com/fis/latest/APIReference/API_GetExperiment.html) · [FIS 网络动作](https://docs.aws.amazon.com/fis/latest/userguide/fis-actions-reference.html#aws-network-disrupt-connectivity)

`experiment` 和 `resolved_targets` 各用 `{path, sha256}` 固定原始 API 响应。封装的 `scope` 分别为 `AWS_FIS_GET_EXPERIMENT` 和 `AWS_FIS_LIST_EXPERIMENT_RESOLVED_TARGETS`，后者加 `requested_experiment_id`，填写读取实际目标时发出的实验 ID。`phases` 的 `before`、`isolated`、`held`、`resumed` 各固定 `subnets`、`network_interfaces` 和 `network_acls`，对应 `AWS_EC2_DESCRIBE_SUBNETS`、`AWS_EC2_DESCRIBE_NETWORK_INTERFACES`、`AWS_EC2_DESCRIBE_NETWORK_ACLS`。每份封装带 `version: 1`、`scope`、`event_id`、`nonce`、整数 UTC 纳秒区间 `observation_unix_ns` 和原始 `response`。子网封装另含原始 `request`，只按批准的 VPC ID 过滤，确保清单覆盖整个获批 VPC。独立观察方确认账户、区域、采集覆盖范围及原始响应完整性。故障 ACK 绑定 `phases.isolated.network_acls` 原件的摘要。 [FIS 实际目标](https://docs.aws.amazon.com/fis/latest/APIReference/API_ListExperimentResolvedTargets.html) · [EC2 网络 ACL](https://docs.aws.amazon.com/AWSEC2/latest/APIReference/API_DescribeNetworkAcls.html)

复验核对目标区全部获批工作负载子网、隔离期间的实际 ACL 关联和有效规则、未受影响的新主网络路径，以及恢复后的原 ACL 和旧主已认证的拒绝响应。旧主须有隔离期间的不可达观测，新主须在该期间合格并在旧主返回后继续提交。成功时报告 `zone_fault_execution_verified`。此证据覆盖经过子网边界的网络流量。可用区供电、同子网流量、托管依赖和幸存服务容量各有独立的验收范围。 [VPC 网络 ACL 的适用范围](https://docs.aws.amazon.com/vpc/latest/userguide/vpc-network-acls.html)

#### 核验可用区隔离期间的提交与资源余量

在新主就绪后、隔离仍持续时取得两份独立的 Kafka `read_committed` 当前尾部点验。按[持续提交采集](#复验旧主恢复后的持续提交)的命令，分别以新主合格状态的精确引用和 `--require-tail-tip` 取得 `opening`、`closing`。两份点验均须使用同一候选、同一 PostgreSQL holder、相同原生 Kafka topic UUID，且匹配到隔离时的 Parser 和 Router 原始响应。复验从前后两个实际尾部之间的原生 Kafka 区间统计新提交的规范状态单元，用保守时间上界计算提交速率下界。已有积压的回放和同一引用的重复发布不能计作新规范进度。

在备用 Parser 和幸存 Router 所在 Linux 主机上并行采集各自的 cgroup v2。使用宿主机初始 cgroup 命名空间和实际 PID、监听地址及端口。采样时段包住两次尾部与服务观察的整个可能区间。示例中的参数按已批准的负载时长及采样间距填写。普通进程版原件要求叶子 cgroup 仅有该进程。 [Linux cgroup v2](https://docs.kernel.org/admin-guide/cgroup-v2.html)

```sh
python3.11 -B integration/tools/acceptance/parser_cgroup_capacity.py capture \
  --manifest /path/to/manifest.json --manifest-sha256 "$approved_manifest_sha256" \
  --role "$candidate_role" --pid "$host_pid" --address "$bind_ip" --port "$bind_port" \
  --sample-count "$sample_count" --interval-ms "$interval_ms" > /path/to/cgroup-capture.json
```

Kubernetes 工作负载在上述命令追加 `--kubernetes-container-id "$approved_container_id"`，使用已批准 Pod 的实际 CRI 容器 ID，去掉 `containerd://` 等运行时前缀。第 2 版原件要求候选进程是容器 PID 1、处于已确认的专用容器叶组且无子 cgroup。每次采样前后核对候选进程和同 PID 命名空间的成员，周期性健康探针使用的 CPU 和内存计入该容器的完整计数。Parser 复验使用 `--placement` 已核对的新主容器与状态卷，并匹配同一运行时收据。Router 复验使用前后两份 `parser_runtime_receipt.py capture --kubernetes-container` 容器收据。 [Kubernetes 存活和就绪探针](https://kubernetes.io/docs/concepts/workloads/pods/probes/)

传入 `parser_field_release.py takeover --capacity APPROVAL SHA256`，同时提供可用区、写者、原生 journal 和 Router 的现场复验证据。批准文件使用 `version: 1`、`scope: FIELD_PARSER_ISOLATED_WORKLOAD_CAPACITY`，固定 `manifest_sha256`、`capture_sha256`、`release_approval_sha256`、`zone_approval_sha256`、`router_approval_sha256`、`writer_journal_approval_sha256`、`event_id`、`nonce`、`observer_clock_uncertainty_ms` 和 `max_parser_tip_distance_ms`。`tips` 的 `opening`、`closing` 各固定 `{path, sha256}`。`workload` 固定 `min_isolated_duration_ms`、`max_router_sample_gap_ms`、`min_canonical_commits` 和 `min_canonical_commits_per_minute`。

`resources` 的 `parser`、`router` 各填原始 cgroup 采集的 `capture: {path, sha256}` 和 `policy`。逐角色政策字段为 `min_samples`、`max_sample_gap_ms`、`max_cpu_usage_bps`、`max_cpu_throttle_bps`、`max_memory_usage_bps` 和 `clock_uncertainty_ms`。所有路径相对批准文件解析。复验核对同一 Linux 进程及 cgroup 祖先配额，使用各主机的单调时钟计算计数器速率，以保守 UTC 窗口关联工作量与资源样本。结果覆盖实测提交速率下的专用进程组或已验证容器的 CPU、内存和节流余量。宿主机、Kafka、PostgreSQL、源 RPC、对象归档和线上整体容量仍需独立测量。 [Linux cgroup 配额和事件](https://docs.kernel.org/admin-guide/cgroup-v2.html)

#### 核验同一隔离负载下的 Kafka 与 PostgreSQL

在确认的工作负载 VPC 隔离期间，从独立观察节点运行候选的 `source-evidence`。用现有检查点观察配置中的只读 PostgreSQL DSN 和 Kafka mTLS 客户端，并固定 `kafka.expected_topic_id`。Kafka 观察账号需要读取 Topic 元数据和当前分区 leader 的 Topic 配置。PostgreSQL 观察账号需要读取 `xone.chain_registry`、`xone.chain_lease`、`xone.chain_journal_binding`，并具备读取统计视图和 `pg_control_system()` 所需权限。采集器只发出读取请求，原件保留两侧每次尝试的独立时间、成功结果或错误码。 [Kafka 请求和响应协议](https://kafka.apache.org/protocol.html) · [PostgreSQL 统计视图](https://www.postgresql.org/docs/16/monitoring-stats.html)

```sh
source-evidence --observe-parser-dependencies --config /path/to/native-observer.json \
  --chain "$chain_key" --event-id "$event_id" --nonce "$armed_nonce" \
  --count "$sample_count" --interval-ms "$interval_ms" --out /path/to/dependency-observations.json
```

在启用可用区与容量复验的命令中另传 `--dependencies APPROVAL SHA256`。独立批准使用 `version: 1`、`scope: FIELD_PARSER_ISOLATED_DEPENDENCIES`，固定 `manifest_sha256`、`capture_sha256`、`capacity_approval_sha256`、`writer_journal_approval_sha256`、`event_id`、`nonce`、`native_event_id`、`chain_key`、原始记录 `capture: {path, sha256}`、`kafka_cluster_id` 和 `postgres_cluster_id`。后者为 PostgreSQL system identifier 的十进制字符串 SHA-256。批准的采样门槛是 `observer_clock_uncertainty_ms`、`min_samples`、`max_sample_gap_ms`、`max_probe_elapsed_ms` 和 `max_pair_skew_ms`。依赖门槛是 `kafka_expected_min_isr`、`min_kafka_isr_headroom`、`min_postgres_connection_headroom`、`min_postgres_sync_standbys` 和 `max_postgres_sync_flush_lag_bytes`。

复验将 Kafka leader、replica、ISR 和生效的最小 ISR 与已验证原生 Topic UUID 对齐，同时把 PostgreSQL 主库、持有者、分配和日志进度绑定到已复验提交。同步或 quorum 候选只在确认是物理 WAL 发送时计入，WAL flush 落后以字节计算。结果覆盖已观测窗口的副本、连接和同步复制余量。Broker 控制面、PostgreSQL 备用节点的故障域和提升、底层资源、源 RPC、归档和全链容量各需相应现场证据。 [Kafka 最小 ISR](https://kafka.apache.org/documentation/#topicconfigs_min.insync.replicas) · [PostgreSQL 物理复制](https://www.postgresql.org/docs/16/warm-standby.html)

#### 核验隔离期间从远端检查点恢复

Router 的私有 checkpoint mTLS 监听器提供 `GET /internal/chains/{chain}/archive-recovery-evidence`，使用现有的同伴证书和 Bearer 凭据。成功响应记录真正走完远端目录、清单与数据校验、Kafka 原生提交校验、有限重放和本地安装的恢复。响应包括远端检查点和恢复终点的完整引用、Kafka 物理游标与原生 Topic UUID，以及恢复开始和结束时间。用现有 Router 现场采样政策与文件参数，向 `parser_field_router_sampler.py` 加 `--archive-recovery --owner-pid "$router_pid"` 留存专用路由的原始响应和连接归属。采集器在对应 Linux 节点直连 Router。开启演练观察时先留存目标 Router 的运行回执，并在隔离窗口内使恢复输入可用，以便对齐实际恢复。

为带有可用区和 Router 消费证据的 `parser_field_release.py takeover` 加 `--archive-recovery APPROVAL SHA256`。独立批准使用 `version: 1`、`scope: FIELD_ROUTER_ARCHIVE_RECOVERY`，固定 `manifest_sha256`、`parser_capture_sha256`、`parser_release_approval_sha256`、`writer_checkpoint_approval_sha256`、`writer_journal_approval_sha256`、`zone_approval_sha256`、`native_event_id`、`event_id`、`nonce` 和 `recovery_clock_uncertainty_ms`。批准的 `policy` 与 `capture` 各填原始文件 `path` 和 `sha256`，`checkpoint` 内填写原始 `manifest: {path, sha256}` 与 `payload_sha256`，`runtime` 使用 `before`、`after`、`instance` 的现有 Router 运行绑定。现场汇总用例可用同名 `archive_recovery` 批准摘要与文件路径。

#### 已观测可用区事故

使用现有 `--zone-fault APPROVAL SHA256` 和 `zone_fault` 现场用例。事故批准使用 `version: 1`、`scope: FIELD_AWS_OBSERVED_AZ_OUTAGE`，固定候选、原始采样、放置、写者区间、用例事件、nonce、链、集群、账号、VPC 和独立时钟误差。使用 `event_arn` 关联 AWS Health 账号专属 EC2 事故；`health` 固定已经结束的原始事件，`affected` 固定事故期间 AWS 标记旧实例受损的原始响应。 [AWS Health 事件](https://docs.aws.amazon.com/health/latest/APIReference/API_Event.html) · [受影响资源](https://docs.aws.amazon.com/health/latest/APIReference/API_AffectedEntity.html)

`phases` 使用 `before`、`impaired`、`held`、`resumed`。每期分别固定原始 `subnets`、`instances` 和 `status`。文件封套含 `version`、`scope`、`event_id`、`nonce`、`observation_unix_ns` 与 AWS 原始 `response`。子网封套另保留整 VPC 查询的 `request`。事故中的 `status` 包含旧实例的系统级不可达及幸存实例正常。采样期间的确认回执固定 `impaired.status`，恢复后核对旧节点的拒权响应，可绑定事故后重新启动的旧节点进程。 [EC2 系统状态](https://docs.aws.amazon.com/AWSEC2/latest/APIReference/API_DescribeInstanceStatus.html)

严格汇总还需同事件容量、依赖和副本放置证据。核对旧主不可达、实际 Kafka 提交推进、PostgreSQL 租约、幸存 Router 消费与资源余量，验证正在服务的 Router 位于事故区外。同一事故可绑定不同链各自的原始采样与提交。同一链的同一事故只计一次。FIS 子网隔离继续使用原批准格式。

复验要求保守时间窗口落在已核实的隔离及 Router 运行期间，原始目录清单与回执一致，且起点和终点对应同一物理 Topic 上已复验的原生提交。通过范围为所测隔离中实际发生的一次归档恢复。归档物理放置和源节点独立性各有单独的证据项。

#### 核验 Router 接管前后实际消费的引用

Router 的私有 checkpoint mTLS 监听器提供 `GET /internal/chains/{chain}/replica-evidence`，使用现有的同伴证书和 Bearer 凭据。该接口在同一次读取中核对当前视图与实际应用的 Kafka 游标，返回完整快照引用、游标、配置摘要和历史缺口。作用域撤权、状态过期或视图与游标不一致时返回 `503 CHAIN_NOT_READY`。

在 Parser 接管采集之前启动一份 Router 采集，持续至旧主返回后新主继续提交。逐链政策为 `version: 1`、`scope: FIELD_ROUTER_CONSUMPTION_POLICY`。固定 `chain_key`、私有直接 HTTPS origin 的 `router_url_sha256`、`config` 中的 `release`、`public_hash` 和 `economic_hash`，以及 `sample_count`、`interval_ms`、`max_sample_ms`、`clock_uncertainty_ms`、`max_sample_gap_ms`、`max_recovery_ms` 和 `max_reference_lag_ms`。至少采样三次，实际次数要覆盖完整接管时序。URL 文件仅存一行直接访问地址。

```sh
python3.11 -B integration/tools/acceptance/parser_field_router_sampler.py \
  --policy /path/to/router-policy.json --policy-sha256 "$approved_router_policy_sha256" \
  --router-url-file /path/to/router-private-url --router-token-file /path/to/router-peer-token \
  --router-tls-ca-file /path/to/ca.pem --router-tls-cert-file /path/to/collector.pem \
  --router-tls-key-file /path/to/collector.key --owner-pid "$router_pid" --output /path/to/new-router-capture
```

在目标 Router 所在的 Linux 节点运行采集，进程须能读取指定 PID 的 `/proc` 和 socket 描述符。严格封版逐条核对实际 HTTP 响应的连接归属，包括 `503 CHAIN_NOT_READY`。副本放置复验使用两台 Router 各自的连接原件，归档恢复使用归档路由的连接原件。旧采集仍可独立复验，严格封版把缺少该绑定的接管用例列在 `missing_router_socket_binding_cases`。

复验时给 `parser_field_release.py takeover` 加 `--router-consumption APPROVAL SHA256`，同时提供 v2 写者检查点和包含旧主返回后提交的 `--writer-journal-interval`。Router 批准为 `version: 1`、`scope: FIELD_ROUTER_CONSUMPTION`，固定 `manifest_sha256`、`parser_capture_sha256`、`parser_release_approval_sha256`、`writer_checkpoint_approval_sha256`、`writer_journal_approval_sha256`、`event_id` 和 `nonce`。`policy`、`capture` 各自填写文件的 `path` 和 `sha256`。`runtime` 的 `before`、`after` 分别固定 `dex-router` 进程对私有监听地址与端口的 Linux 回执，`instance` 按现场运行时期间的格式填写端点及两个回执摘要。现场验收方独立确认私有端点与实际进程、发布配置和 Kafka 部署的对应关系。

复验核对同一 Router 在故障前、备主接管后和旧主返回后的完整引用及游标。实际就绪的样本必须命中已复验 Kafka 区间中的原记录，使用批准的 topic 名称摘要、partition 和精确 next offset。三个锚点核对正常 Parser 发布的历史缺口。报告区分已认证的未就绪响应与不可达样本，采样间隔和首次恢复时间使用保守上界。通过记录 `router_consumption_verified`。已绑定原生 UUID 的 Router 返回 `version: 2`，附 `topic_id`。验收区间内所有就绪回执的 UUID 都与独立 Kafka 取证一致时，才记录 `router_native_topic_identity_verified`。旧版 v1 回执仍可复核引用和游标。

Router 在进程内按链固定首次合格的物理 topic UUID，批量消费前后用同一 Kafka 客户端复核。同名 topic 重建时撤下该链就绪和旧游标，其他链独立跟进。来自 owner、同伴或远端目录且沿用旧格式的冷检查点，在物理 UUID 已知时须在同一 UUID 上找到精确的已提交记录。此前不完整的记录可由已完整验证的新锚点跨越，新锚点以后的尾窗仍校验连续性。原进程内已绑定的游标可在同一 UUID 上续读留存尾窗。进程重启后的新 Router 从独立验证的完整 Kafka 锚点建立绑定。生产故障域、持续容量和完整发布准入各有独立验收。

本地用 `reorg_smoke.py --transport kafka --parser-only --parser-router-consumption` 运行真实 PostgreSQL、Kafka 和双 Router 回归。该用例保留私有 mTLS 响应，并检查仅连接被围栏旧主的空状态 Router 无法提供旧快照。

##### 点验实际使用的链状态库

为 Linux 挂载采集命令加 `--chain-key` 取得 v2 回执。该模式从目标进程打开目录，核对链专属 KV 的 `LOCK` 文件、inode、设备和挂载 ID，并用内核 `fdinfo` 确认完整文件的排他写锁由该进程持有。Go Pebble 和 Rust RocksDB 使用同一目录约定。采集仅读取路径和内核状态。 [Linux proc 文件系统](https://docs.kernel.org/6.1/filesystems/proc.html)

在开场前分别采 `old` 与 `new`，在最后一个现场样本结束后、结束运行时回执前再次采接管新主，记为 `survivor`。放置批准用 `version: 2`，在 `mounts` 中为三份 v2 回执分别固定 `path` 和 `sha256`。复验要求三份回执的链均吻合，且接管新主前后的挂载、锁文件 inode 和运行身份保持一致。`parser_kv_mount_verified` 记录这些采样点上的实际使用。持续持锁、物理磁盘故障及跨节点、跨可用区恢复继续按各自证据验收。

Linux 受控容量回归由 `XONE_PARSER_STORAGE_FAULT_TEST=1` 启用，`XONE_STORAGE_FAULT_GO_PARSER` 指向正常 Go Parser。夹具要求 `/runtime` 是空的独立 32–96 MiB tmpfs，使用两个同链受控 RPC 端点。运行 `test_parser_storage_fault_process.py` 会把专用测试文件写到 `ENOSPC`，检查活跃写入和满卷重启，并在释放空间后核对同一卷上的精确快照和进程锁。如果活跃进程在满卷时还能从已分配空间继续提交，活跃写入失败结论保持待验证。满卷重启验收要求 Parser 自身报告 `ENOSPC` 且拒绝对外就绪。

同一测试文件以 `XONE_PARSER_FSIZE_FAULT_TEST=1` 启用活跃 WAL 写失败场景。夹具先核对就绪状态、链 KV 锁和实际打开的 WAL，然后只把受控子进程的软 `RLIMIT_FSIZE` 降至该 WAL 的逻辑末尾。随后推进受控链，要求 Parser 输出 `state_store_fatal` 事件，`storage_operation` 为 `commit` 且 `io_errno` 为 `EFBIG`，并证实读请求退场。解除限制后用正常进程同卷复验精确链头及 KV 锁。此场景测量 Linux 文件大小限制下的活跃提交失败及同卷恢复，真实活跃满盘和现场物理故障分别验收。 [Linux 文件大小限制](https://www.man7.org/linux/man-pages/man2/prlimit.2.html)

Linux 双 Go Parser 夹具使用实际的隔离 mTLS PostgreSQL 和 Kafka。向旧主施加 WAL 文件大小限制后，检查旧主退出。备主先拒绝低于 Kafka 已提交高度的 finalized RPC 基线，源追平后取得新代际。旧主从原 KV 重启后仍拒绝状态、基线和检查点读取。独立观察器读取 Kafka 已提交区间，关联旧主、首次接管、旧主重启和新主后继提交。运行需要宿主机 Python 3.11、OpenSSL、支持 host network 的 Linux Docker、预先拉取的 `postgres:16-alpine`、`apache/kafka:3.9.1` 和 `python:3.11-slim-bookworm`，以及同平台的正常 `chain-parser-go-linux` 和 `source-evidence-linux` 二进制。可用 `XONE_STORAGE_TAKEOVER_PYTHON_IMAGE` 和 `XONE_STORAGE_TAKEOVER_PYTHON` 指定本地 worker 镜像及其中的 Python 路径。

```sh
XONE_STORAGE_TAKEOVER_TEST=1 \
  XONE_STORAGE_TAKEOVER_CANDIDATE_DIR=/path/to/linux-candidate \
  python3.11 -B -m unittest discover -s integration/tools/acceptance/tests \
  -p test_parser_storage_takeover_process.py -v
```

默认在候选目录下新建 `live-storage-takeover` 保存证据。重跑时用 `XONE_STORAGE_TAKEOVER_OUTPUT` 指定另一个新目录。故障域和 RPC 源为本机受控环境。

本机可用两个正常 Rust Parser 和受控 finalized Bank 复验 mTLS 接管。测试使用独立状态目录及 TLS 服务端证书，暂停旧进程并在恢复后直接检查其状态和检查点读取。

```sh
XONE_PARSER_FIELD_RUST_TAKEOVER_TEST=1 XONE_FIELD_RUST_PARSER=/path/to/chain-parser-rust \
  python3.11 -B -m unittest discover -s integration/tools/acceptance/tests \
  -p test_parser_field_takeover_process.py -k test_rust_owner_mtls_takeover_collects_and_replays -v
```

### 备用 Parser 持久跟读复验

使用两个正常解析器构建运行以下用例。Go 和 Rust 分别启动主、备进程，使用同一组隔离 PostgreSQL、Kafka 和 mTLS 连接。备用实例初次启动时，其 RPC 返回 503。用主实例的状态和 Bootstrap 校验备用实例持久化的提交及游标，随后恢复备用实例的 RPC，用同一状态目录重启并核对原游标和下一笔提交。暂停旧主前，让主实例在备用进程停止期间额外提交一笔。新主须从原镜像核对该后续提交，取得更高的写入代际。旧主恢复后仍须拒绝状态和检查点读取。用例最后以全新状态目录启动第三个实例，核对 Kafka 全窗回退及新提交。

```sh
XONE_PARSER_STANDBY_PROCESS_TEST=1 \
  XONE_FIELD_GO_PARSER=/path/to/chain-parser-go XONE_FIELD_RUST_PARSER=/path/to/chain-parser-rust \
  XONE_FIELD_ARTIFACTS=/path/to/new-local-artifacts \
  python3.11 -B -m unittest discover -s integration/tools/acceptance/tests \
  -p test_parser_standby_process.py -v
```

报告写入 `standby-follow/report.json`，记录同一宿主机的受控复验。

### Kafka 日志裁剪后的接管

在隔离 PostgreSQL 和 Kafka 中启动正常 Go Parser，留存已提交检查点。停主后通过 `DeleteRecords` 完全裁剪原 topic。以下两案分别使用全新的输出目录，检查点通过 `--require-tail-tip --unit-out` 保存 v3 回执和原始 JournalUnit，并核对提交载荷摘要。

保留完整的 PostgreSQL 恢复投影时，新主使用空 KV 从区块 280 重建基线，随后继续提交 281。逐次核对写者代次、历史缺口、提交序号和同一 Topic ID 的物理偏移。

同一命令增加 `XONE_KAFKA_COLD_ROUTER=/path/to/dex-router` 可复验 Parser 和 Router 同时空盘。先启动 Router，检查缺少源时的健康、私有 mTLS 副本回执和报价均不可用，再启动 Parser。对两个提交逐一核对物理 Topic、图、视图和历史缺口，从第二个受控 RPC 按区块哈希读取储备并复算双向 ExactIn。仅有储备时要求 ExactOut 返回 `NO_ROUTE`，单列为拒绝样本。

同时增加 `XONE_KAFKA_COLD_PAIR_IDENTITY=1`，使用固定 Ethereum DAI/WETH 归档的池代码、工厂和币种身份，在本地 `evm:31337` 上复验双向 ExactIn 和 ExactOut。两份 RPC 同用测试链，区块、回执和储备均为合成数据。每次运行使用新的输出目录，查看 `summary.json` 的 `router`。时间从启动新 Parser 或推进下一块前开始，包含轮询与 HTTP 检查。

```sh
XONE_PARSER_KAFKA_COLD_TEST=1 \
  XONE_KAFKA_COLD_GO_PARSER=/path/to/chain-parser-go \
  XONE_KAFKA_COLD_SOURCE_EVIDENCE=/path/to/source-evidence \
  XONE_KAFKA_COLD_ARTIFACTS=/path/to/new-cold-artifacts \
  python3.11 -B integration/tools/acceptance/tests/test_parser_kafka_loss_process.py \
  -v ParserKafkaLossProcessTests.test_go_empty_owner_recovers_from_projected_floor_and_continues_after_full_retention
```

模拟旧库缺少完整恢复投影时，用空 KV 启动新主时，核对新主实际取得租约并报告 `JOURNAL_COMMITTED_FLOOR_MISSING`，同时确认 PostgreSQL 提交水位和 Kafka 尾端均未推进。随后从原 KV 重启并推进来源，接管须在同一 topic 上发布新基线。报告包含裁剪前后的 Topic ID、偏移、控制面水位和检查点。

```sh
XONE_PARSER_KAFKA_LOSS_TEST=1 \
  XONE_KAFKA_LOSS_GO_PARSER=/path/to/chain-parser-go \
  XONE_KAFKA_LOSS_SOURCE_EVIDENCE=/path/to/source-evidence \
  XONE_KAFKA_LOSS_ARTIFACTS=/path/to/new-local-artifacts \
  python3.11 -B -m unittest discover -s integration/tools/acceptance/tests \
  -p test_parser_kafka_loss_process.py -v
```

Rust 普通 finalized RPC 的真实接管回归还检查空盘误配到另一个全新 topic。为 `finalized_rpc_takeover_rejects_stale_and_conflicting_source_at_the_kafka_tip` 准备隔离的 PostgreSQL 和 Kafka，以及两个空的单分区 topic `test.rust-finalized-rpc-takeover`、`test.rust-replacement-cold`。该用例验证替换日志保持为空、旧日志保留原提交尾端。

正常 Parser 按 `xone.chain_journal_binding` 中的 topic 名称和 Kafka 原生 Topic ID 核对日志身份。升级时先向 PostgreSQL 应用新版 `postgres/schema.sql`，再向已授权的解析写角色授予 `xone.bind_journal_topic(text,text,bigint,text,bigint,text,uuid,boolean)` 的执行权限。已有日志首次绑定时保留与原 KV 最后提交完全相同的 Kafka 尾部。遇到 `JOURNAL_TOPIC_BINDING_UNPROVEN` 时，从留存的原日志恢复该证据。旧版本 Parser 仍可能取得租约时，这项保护只覆盖采用新版本的实例。

同名 topic 重建夹具删除真实旧 topic，再在替换 topic 中写入并裁剪占位记录，使其物理起止 offset 与旧日志裁剪场景一致。原 KV 重启时须报告 `JOURNAL_TOPIC_ID_CHANGED`，绑定和两侧提交水位保持原样。

```sh
XONE_PARSER_KAFKA_REPLACEMENT_TEST=1 \
  XONE_KAFKA_REPLACEMENT_GO_PARSER=/path/to/chain-parser-go \
  XONE_KAFKA_REPLACEMENT_SOURCE_EVIDENCE=/path/to/source-evidence \
  XONE_KAFKA_REPLACEMENT_ARTIFACTS=/path/to/new-local-artifacts \
  python3.11 -B integration/tools/acceptance/tests/test_parser_kafka_loss_process.py \
  -v ParserKafkaLossProcessTests.test_go_warm_owner_rejects_same_name_replacement_after_full_retention
```

### Base Aerodrome Slipstream Swap

Base Go Parser 使用 `slipstream_journal: true` 时，已准入的 `aerodrome-slipstream` 或 `aerodrome-slipstream-context` 池可发布 `base-slipstream-swaps/1`。同一范围的 Aerodrome V2 和标准 Uniswap V2、V3 事实也由此版本保留。Slipstream 的事件主题与标准 V3 相同，池归属由已准入的合约身份决定。 [Slipstream 合约事件](https://raw.githubusercontent.com/aerodrome-finance/slipstream/main/contracts/core/interfaces/pool/ICLPoolEvents.sol)

```sh
(cd chain-parser-go && go test -race -count=1 ./internal/service -run '^TestNativeBaseHistoryReplaysSlipstreamSwap$')
python3.11 -B integration/tools/acceptance/r02_public_factory_process.py \
  --case slipstream-swaps-follow --restart-owner \
  --parser-bin chain-parser-go/bin/chain-parser-go --router-bin dex-router/target/debug/dex-router
```

固定块回归核对双源原生回执、交易事实和历史重放。工厂用例核对创建块的准入边界、Router 撤价和恢复、四个连续子块的同代提交及固定块双向报价，并逐项核对 `48157130` 的 Swap。

`slipstream-swaps-follow --slipstream-state-proof --parser-only` 复用两条原始来源在 `48157125–48157130` 的整块回执，按来源、原请求和区块哈希匹配。按高度读取的区块仍核对封存区块的父哈希、有序交易和承诺根。新采集分别记录前两块和后四块的封存包摘要，离线从同一封存包重验复用响应。历史状态证明可通过归档 RPC 或下方的固定窗口证明包取得。 [六块封存包与独立校验](test/source/deployment-catalog/README.md#base-slipstream-固定后继块)

区块解析阶段可单独采集和重放 `48157125–48157130` 的工厂窗口。采集保留双源原始 JSON-RPC 响应、能力探测记录和摘要，重放用验收二进制中的正常 Go Parser 验证准入前拒绝、原生创池和初始化、重启后恢复、连续提交及 Swap 事实。

```sh
python3.11 -B integration/tools/acceptance/r02_public_factory_process.py \
  --case slipstream-swaps-follow --slipstream-state-proof --parser-only --restart-owner \
  --parser-acceptance-bin chain-parser-go/bin/chain-parser-acceptance --capture-directory /path/to/slipstream-capture
python3.11 -B integration/tools/acceptance/r02_public_factory_process.py \
  --case slipstream-swaps-follow --slipstream-state-proof --parser-only \
  --parser-acceptance-bin chain-parser-go/bin/chain-parser-acceptance --replay-directory /path/to/slipstream-capture
```

归档运营方可以单独交付固定窗口的 `eth_getProof` 原始请求和响应。采集时配置 `XONE_EVM_STATE_PROOF_RPC` 指向可读 Base 链身份和能力探测的专用 RPC，并提供证明包及独立取得的文件 SHA-256。

```sh
python3.11 -B integration/tools/acceptance/r02_public_factory_process.py \
  --case slipstream-swaps-follow --slipstream-state-proof --parser-only --restart-owner \
  --parser-acceptance-bin chain-parser-go/bin/chain-parser-acceptance \
  --fixed-proof-archive /path/to/base-fixed-proofs.json --fixed-proof-archive-sha256 "$BASE_FIXED_PROOFS_SHA256" \
  --capture-directory /path/to/slipstream-capture
```

证明包是 JSON 对象，包含整数 `version`（`1`）、`scope`（`BASE_FIXED_SLIPSTREAM_STATE_PROOFS`）、`chain_key`（`evm:8453`）、`genesis_hash`、`source_host` 和 `proofs` 数组。`source_host` 只填写供应方的小写主机名并省略结尾点。数组每项包含整数 `block_number`、精确的 `block_hash`、原始 JSON-RPC `request` 和 `response` 对象。组合支持按固定高度、固定哈希或规范哈希选择器读取请求范围。同一账户的多个响应仅在账户证明及重叠槽位一致时合并。

采集要求证明包覆盖正常 owner 在窗口内实际请求的账户及槽位。先用 `48157126` 的 MessagePasser 与 `48157130` 的 Slipstream 池状态确认归档能力，再准备所有相关块的请求。未命中或离线时与留存 RPC 响应不一致会使验收失败。Go owner 仍逐项以固定区块的执行状态根验证账户及存储证明。采集目录保留原始证明包 `fixed-proof-archive.json`，`capture.json` 记录其 SHA-256 及供应方主机与运营方摘要。独立状态见证同时校验这两个来源摘要。上面的离线命令直接使用留存文件和摘要，可通过 `--expected-capture-sha256` 固定独立取得的采集清单摘要。

<a id="polygon-v2-swaps"></a>

### Polygon Uniswap V2 与 QuickSwap V2 Swap

```sh
(cd chain-parser-go && go test -race -count=1 ./internal/service -run '^TestNativePolygonHistoryReplaysV2Swaps$')
for case in polygon-uniswap-v2-window polygon-quickswap-v2-window; do
  python3.11 -B integration/tools/acceptance/r02_public_factory_process.py \
    --case "$case" \
    --parser-bin chain-parser-go/bin/chain-parser-go --router-bin dex-router/target/debug/dex-router
done
python3.11 -B integration/tools/acceptance/r02_public_factory_process.py \
  --case polygon-follow --restart-owner \
  --parser-bin chain-parser-go/bin/chain-parser-go --router-bin dex-router/target/debug/dex-router
```

两个 WPOL/USDC 池分别核对工厂地址和 runtime 摘要，使用同一 V2 数学和 `uniswap-v2/1` 解码。固定窗口通过 dRPC 与 QuickNode 核验 Bor 区块和回执，使用 PublicNode 的日志复核成交，再在全部快照上核对双向 ExactIn 和 ExactOut。`polygon-follow` 使用 Uniswap V2 与动态发现的 Uniswap V3，重启后核对 `uniswap-v2-v3-swaps/1` 范围及单池和两跳报价。 [Uniswap V2 部署](https://developers.uniswap.org/docs/protocols/v2/deployments) · [QuickSwap 部署](https://docs.quickswap.exchange/overview/contracts-and-addresses)

<a id="arbitrum-sushiswap-v2-swap"></a>

### Arbitrum SushiSwap V2 Swap

```sh
(cd chain-parser-go && go test -race -count=1 ./internal/service -run '^TestNativeArbitrumHistoryReplaysSushiV2Swaps$')
python3.11 -B integration/tools/acceptance/r02_public_factory_process.py \
  --case arbitrum-sushi-v2-window \
  --parser-bin chain-parser-go/bin/chain-parser-go --router-bin dex-router/target/debug/dex-router
python3.11 -B integration/tools/acceptance/r02_public_factory_process.py \
  --case arbitrum-sushi-v2-follow --restart-owner \
  --parser-bin chain-parser-go/bin/chain-parser-go --router-bin dex-router/target/debug/dex-router
```

固定窗口的区块正文和回执来自 Tenderly 与 dRPC，公开日志由 Arbitrum 官方 RPC 核对，金额参考来自 Tenderly 与 BlastAPI。混合池用例复验重启后的 Sushi V2 与 Uniswap V3 事实范围、单池和两跳报价。

<a id="avalanche-lfj-v21-swap"></a>

### Avalanche Liquidity Book V2.1 Swap

```sh
(cd chain-parser-go && go test -race -count=1 ./internal/service -run '^TestNativeAvalancheHistoryReplaysLFJV21SwapBinsWithGrossInput$')
python3.11 -B integration/tools/acceptance/r02_public_factory_process.py \
  --case avalanche-lfj-follow --restart-owner \
  --parser-bin chain-parser-go/bin/chain-parser-go --router-bin dex-router/target/debug/dex-router
python3.11 -B integration/tools/acceptance/r02_public_factory_process.py \
  --case avalanche-lfj-settled-window \
  --parser-bin chain-parser-go/bin/chain-parser-go --router-bin dex-router/target/debug/dex-router
```

固定块回归比较双源原生承诺、第三源事件及 Go 历史回放，覆盖本块回执根和后继块提交的延迟回执根。工厂用例复验池准入、重启恢复、后继块的 LFJ journal 范围和同块双向 ExactIn、ExactOut。

1209 档窗口以 `98608164` 为基线，依次验证以 `98608170` 和 `98608171` 结尾的结算提交。启用 `bin_read_tree` 时同时开启 `bin_read_multicall` 与 `parallel_bin_traversal`，配置要求 Avalanche LFJ V2.1 的已核验原始实现。区块及回执从 Avalanche 官方 RPC 和 PublicNode 预取，状态通过同块哈希读取。报价和 Swap 参考由 Avalanche 官方 RPC 与 Tenderly 分别核对。

<a id="ethereum-uniswap-v3-swap-window"></a>

Ethereum 的标准 Uniswap V3 池可沿用相同入口。使用 `--chain ethereum --pool-protocol uniswap-v3 --commits 32 --require-swaps`，两个解析 RPC 设为 `https://eth.drpc.org` 与 `https://mainnet.gateway.tenderly.co`，两个 QuoterV2 来源设为 `https://mainnet.gateway.tenderly.co` 与 `https://ethereum-rpc.publicnode.com`。主网复验使用 `--window-timeout 820 --max-finalized-age-seconds 1800 --max-tail-blocks 384 --block-stage-workers 2 --poll-interval-ms 12000`。封存回放允许在两个来源之间复用完全匹配的哈希固定状态请求，每一笔复用计入报告的 `rerouted_state_requests`。区块正文和回执仍从各自来源核验。

从 `chain-parser-go` 运行 `go test -race ./cmd/replay-beacon-window -run '^TestEthereumUniswapV3WindowConnectsToBeaconFinality$'`，可离线重验这组窗口的信标签名及执行头连接。测试使用单独固定的检查点根、采集时间和七天检查点时效，逐头验证报价窗口 `26540441–26540473` 到签名执行块 `26540633` 的路径。 [信标来源目录](https://eth-clients.github.io/checkpoint-sync-endpoints/#mainnet)

Avalanche 高度 101,689,767–101,689,806 的归档保留了 840 条封存记录。复验会重建 32 个同代提交、2 条 Swap 和连接到后继 finalized 头的 60 个区块头。

```sh
xone_window=$(mktemp -d)
xone_archive=integration/test/source/deployment-catalog/evidence/avalanche-finalized-window-101689767.tar.gz
printf '%s  %s\n' 676c6c362d60f99355ff605a923f5d40f9ecaeeb1412d3bf407d7ad559cf4f0c "$xone_archive" | shasum -a 256 -c - &&
  tar -xzf "$xone_archive" -C "$xone_window" &&
  (cd chain-parser-go && go build -o "$xone_window/replay-beacon-window" ./cmd/replay-beacon-window) &&
  python3 -B integration/tools/acceptance/public_evm_window.py --chain avalanche --commits 32 \
    --replay-directory "$xone_window" --replay-binary "$xone_window/replay-beacon-window"
```

V3 连续窗口在首末固定高度逐项复核 tick spacing、bitmap 和初始化 tick 的流动性。OP Mainnet 与 Base 优先用独立的官方 RPC 和 Tenderly 查询各自的池状态。报告记录实际响应的来源及核验后的池数据。

OP Mainnet、Base 和 Arbitrum 的 finalized 高度越过末次提交时，可用后继 finalized 头作为结算锚点。采集并行读取最多 4,096 个编号头并核对父哈希，Go 离线阶段逐个重算原生区块哈希。

Arbitrum 高度 528,430,660–528,430,724 的归档包含 64 个连续提交、1,243 条 owner 原始记录和 34 条首末池状态核对响应。Tenderly 在首末高度各核对 239 个初始化 tick。复验报告 SHA-256 为 `1d5a2a4815e3f243d9bd1ae740c67358c3056f72dfaf27bcefa4cc57c575edb5`。

```sh
xone_window=$(mktemp -d)
xone_archive=integration/test/source/deployment-catalog/evidence/arbitrum-finalized-window-528430660.tar.gz
printf '%s  %s\n' 7b2ba649ea450a1b14ad8c7fb7a8f2f7340c2e732d0bafff8cf59699215d3bc8 "$xone_archive" | shasum -a 256 -c - &&
  tar -xzf "$xone_archive" -C "$xone_window" &&
  (cd chain-parser-go && go build -o "$xone_window/replay-beacon-window" ./cmd/replay-beacon-window) &&
  python3 -B integration/tools/acceptance/public_evm_window.py --chain arbitrum --commits 64 \
    --replay-directory "$xone_window" --replay-binary "$xone_window/replay-beacon-window"
```

<a id="arbitrum-uniswap-v3-swap-window"></a>

Arbitrum 的 Uniswap V3 Swap 窗口 `529372720–529372753` 沿用上述命令，归档换为 `arbitrum-uniswap-v3-finalized-window-529372720.tar.gz`，使用 `--pool-protocol uniswap-v3 --commits 33 --require-swaps`。归档 SHA-256 为 `40459326372b5a0d2adfa494ddf8b6cc97a478dc30c6e89832637cfcd57c9b76`。现场与优化模式冷回放的报告 SHA-256 均为 `ffb298c73fdaf55e733ef046446937870e6b5fb512e9cfd51565bca94fa0621e`。

Base 高度 63,641,334–63,641,410 的归档包含 76 个连续提交、1,490 条 owner 原始记录和 34 条首末池状态核对响应。两端各复核 211 个初始化 tick。复验报告 SHA-256 为 `c917067f00f65958ae8418dd7ba67e722b88a87f49adbee24510137131e31a48`。

```sh
xone_window=$(mktemp -d)
xone_archive=integration/test/source/deployment-catalog/evidence/base-finalized-window-63641334.tar.gz
printf '%s  %s\n' b815da41d1957b2f8b5de70cef95e77757d0231ea8e9497cc57b15c0b43ecf32 "$xone_archive" | shasum -a 256 -c - &&
  tar -xzf "$xone_archive" -C "$xone_window" &&
  (cd chain-parser-go && go build -o "$xone_window/replay-beacon-window" ./cmd/replay-beacon-window) &&
  python3 -B integration/tools/acceptance/public_evm_window.py --chain base --commits 76 \
    --replay-directory "$xone_window" --replay-binary "$xone_window/replay-beacon-window"
```

Base 高度 64,002,232–64,002,264 的现场复验使用采集器自动选择的后继 finalized 头。沿用上述命令，归档改为 `base-finalized-window-64002232.tar.gz`，归档 SHA-256 为 `d2aeda823f3e10c966e52374215e8e9a1e4565cb0f342a5d170fd6916db58173`，提交数为 `32`。离线报告 SHA-256 为 `3a3a609c369fa0caa0f159b02559bb87e5a56c51504030c2c0088b659fd3c4e4`。

<a id="base-uniswap-v3-swap-window"></a>

Base 的 Uniswap V3 Swap 窗口 `65006610–65006642` 沿用上述命令，归档换为 `base-uniswap-v3-finalized-window-65006610.tar.gz`，使用 `--pool-protocol uniswap-v3 --commits 32 --require-swaps`。归档 SHA-256 为 `94be7fd89e797656074d03adb4c6a26b238ffad190bd39414a5df163d44721f5`。现场及冷回放报告的 SHA-256 均为 `1252e686e707bd096415578261968ca76efd6023dead4aa51a2a0f5c2ee0ec28`。

OP Mainnet 高度 160,197,183–160,197,215 的归档包含 32 个同代连续提交、572 条 owner 原始记录及 38 条独立池状态响应。Go 把末次提交连接到 finalized 高度 160,197,357，逐个重算 143 个区块头。OP 官方 RPC 在窗口两端各复核 28 个初始化 tick。沿用上述复验命令，将归档改为 `op-finalized-window-160197183.tar.gz`，使用 `--chain optimism --commits 32`。归档 SHA-256 为 `cc17dcb34d6d0b47d4b79927a96532f615ee0f889a72a3aae7c3641426272da0`，离线报告 SHA-256 为 `70c2a979b30e0f5f6dc8c8d1b4933d8e7bef57d2adfdce69e754672f2f91fe9f`。

OP Mainnet 使用 512 MiB 归档预算的现场复验覆盖高度 160,197,930–160,197,994，共 64 个同代连续提交。保留 1,144 条 owner 记录、38 条独立池状态响应及通往 finalized 高度 160,198,135 的 142 个原生区块头。复验使用 `op-finalized-window-160197930.tar.gz` 和 `--chain optimism --commits 64`。归档 SHA-256 为 `7c208ce53b0ca1b6264c1b71bed757416ab446928c3010add5176b7e06b95cf6`，离线报告 SHA-256 为 `96f8b0dd284976a76dce1d194c24996f062dcc69181c4afe76a53400809f5506`。

<a id="op-uniswap-v3-swap-window"></a>

OP Mainnet 的 Uniswap V3 Swap 窗口覆盖 `160295585–160295617`，独立日志和两组末块 QuoterV2 响应随 907 条 owner 记录归档。现场与离线报告的 SHA-256 均为 `cf1212ed814bc8dcf737dfc416a618cbd1b6fefba88d9918c1df15ee5dbaabb2`。OP Mainnet 和 Arbitrum 的验收入口在候选日志来源中优先选用解析器配置之外的端点。请求失败可以切换，头和日志核对不一致会拒绝该窗口。

`--require-swaps` 支持最长 256 个连续区块的日志核对。验收按每个请求最多 64 块读取同一来源的日志，再将合并结果与整个 journal 窗口逐项比较。需要切换来源时，从头重新读取该窗口。

```sh
xone_window=$(mktemp -d)
xone_archive=integration/test/source/deployment-catalog/evidence/op-uniswap-v3-finalized-window-160295585.tar.gz
printf '%s  %s\n' 2cca847d8d1f8403ad16f223ca49beee4198c716afc0576d10a83f69c8223452 "$xone_archive" | shasum -a 256 -c - &&
  tar -xzf "$xone_archive" -C "$xone_window" &&
  (cd chain-parser-go && go build -o "$xone_window/replay-beacon-window" ./cmd/replay-beacon-window) &&
  python3.11 -B -O integration/tools/acceptance/public_evm_window.py --chain optimism \
    --pool-protocol uniswap-v3 --commits 32 --require-swaps \
    --replay-directory "$xone_window" --replay-binary "$xone_window/replay-beacon-window"
```

`public-bsc-swap-test` 要求同代窗口中至少有一条固定 Pancake V2 池的 Swap。两个配置端点提供原生区块、回执和连续 journal，NodeReal 的固定高度状态读取只作为 BSC 池状态见证，不能替代两个 owner 来源或原生提交证据。另用 PublicNode 的区间日志逐项核对 journal 中的区块哈希、交易及日志索引和四个原始金额。离线重建比较完整事实批次，并选一个非空块走历史读取及原生回执证据复验。结果包含窗口、Swap 和历史数据集摘要。

`public-solana-replay-test` 依次用 Solana 官方端点和 Pocket 作为账户来源，重启同一个 Rust 解析器，每次用另一端点复核 finalized slot 的块哈希、父哈希和时间。两次发布后关闭解析器，从原始 RPC 归档重放两个池快照。输出包含实际端点、slot、读取编号、调用次数、不同响应数及快照摘要。重启后的发布序号和代次由在线服务分配，验收分别核对它们是否推进，以及来源状态能否重放。命令退出时删除本次归档。

Solana 长缺口的受控进程验收使用仓库封存的 Raydium CPMM 池数据。按每槽 400 毫秒构造相当于 1 小时、1 天和 30 天的槽位跨度，重新启动保留旧状态的正式 Parser 和空状态的 Router。历史 worker 的执行配额为零，报告记录旧锚点复核、缺口、首个合格基线、首个报价范围及首笔 FAST 报价耗时。默认使用 HTTP development journal。附加 `--kafka-retention` 时，每个场景使用专用 PostgreSQL 和 Kafka，在两服务停止后删除旧日志，再核对过期游标、Kafka 最早可读位置和恢复后的当前游标。两种方式都逐项核对免地址 ExactIn、ExactOut 返回的缺口与 Parser 快照一致，并验证随后一个 finalized 槽位上的报价继续披露同一停机缺口。启动本机前端后，附加 `--browser` 可复验 Chromium 中的缺口显示。

```sh
python3.11 -B integration/tools/acceptance/r04_solana_head_first_recovery.py \
  --parser-bin chain-parser-rust/target/release/chain-parser-rust \
  --router-bin dex-router/target/release/dex-router
```

Ethereum 连续窗口使用 `make -C integration public-signed-window-test`。从空目录启动，使用 Go 开发配置中的执行层 RPC 以及 PublicNode 信标接口，等待两个不同的签名最终化头。采集时限为 30 分钟。随后冻结响应，重新启动解析器，校验连续 journal、两个 Router 的整数报价、重启恢复和原始字节重放。命令退出时清除采集响应、状态目录和测试报告。仓库固定的信标检查点受七天时效约束；更新时通过 `BEACON_CHECKPOINT_ROOT` 指定经独立确认的主网检查点。整个过程只读。

各服务单独构建和测试仍使用 `make -C <service> build/check/contract-test`。integration 不复制 Go/Cargo 的构建实现，也不是服务编译依赖。

## 并发报价与存证核对

在仓库根目录使用已构建的 Go 解析夹具和 Router。输出目录须尚未创建。

```bash
python3 -B integration/tools/acceptance/concurrent_quote_evidence.py \
  --go-parser chain-parser-go/bin/fixture-parser-go \
  --router dex-router/target/debug/dex-router \
  --out integration/artifacts/local/concurrent-quote-evidence
```

脚本在回环地址启动两个进程，使用固定 V2 单池数据。ExactIn 和 ExactOut 各并发请求 8 次，再更换调用者并重查原请求。脚本核对金额、调用者隔离、状态年龄刷新和首次报价存证。用 `report.json` 中的 `request_to_quote` 关联响应头 `x-request-id`、`dex-router.log` 中的 `quote_trace` 和报价发布事件。成功时共 20 条请求追踪、4 次发布。该测试不需要主网或签名。

## PostgreSQL / Kafka 集成

```bash
make -C integration journal-integration-test
make -C integration kafka-smoke-test
make -C integration durable-journal-test
```

`journal-integration-test` 依次运行 Go 的 control、journal、reducer 和 service 四组检查。service 同时连接本轮的 PostgreSQL 和 Kafka，检查链间故障隔离、在线读撤权、启动失败释放租约和提交前失租。四项均须在 Go 事件流中明确通过，跳过或缺项会使报告失败。默认报告为 `integration/artifacts/local/journal-integration.json`。从仓库根目录运行 `python3 -B integration/tools/acceptance/journal_integration.py --out integration/artifacts/local/journal-run` 可指定新的独立目录。

Rust 写入恢复矩阵使用 `xone-solana-ingest` 的库测试二进制。先在 `chain-parser-rust` 下运行 `cargo test --locked -p xone-solana-ingest --lib --no-run`，将输出的测试可执行文件绝对路径设为 `WRITER_BINARY`。从仓库根目录运行以下命令，八个场景分别使用独立的 PostgreSQL 和 Kafka 实例。提交前失租用例使用专用主题 `test.rust-final-gate-fence`。

```bash
python3 -B integration/tools/acceptance/solana_authority_matrix.py \
  --writer-binary "$WRITER_BINARY" --output integration/artifacts/local/writer-recovery --jobs 2
```

测试使用专用回环地址实例与临时凭据。基础设施工具默认查找 `/usr/local/opt/postgresql@13/bin`、`/Library/Java/JavaVirtualMachines/jdk-11.jdk/Contents/Home` 和 `integration/.runtime/deps/kafka_2.13-3.9.1`。可用 `XONE_AUTHORITY_PG_BIN`、`XONE_AUTHORITY_KAFKA_JAVA_HOME` 和 `XONE_AUTHORITY_KAFKA_HOME` 指定本机安装。缺少本地 PostgreSQL 或 Kafka 时工具会为对应服务启动 Docker 容器。数据库使用 `integration/postgres/schema.sql` 初始化。测试退出时关闭本次实例，删除容器及其匿名卷，并清除 `integration/.runtime/infrastructure/` 下本次生成的数据、凭据和日志。

`kafka-smoke-test` 使用两套解析主备和两个独立 Router。停止第一个 Router，换到空状态目录重启，在停机和重建期间向第二个 Router 查询 EVM 和 Solana。每次采样核对本进程就绪状态、夹具池数、报价视图与图版本。恢复后比较两端完整快照引用（`snapshotRef`）、消耗量、退款、输出和最低输出。报告保留采样阶段、进程号、时间和二进制摘要。离散采样只能证明采样时刻的可用性。

从仓库根目录复用已构建的夹具时，可指定独立产物和一个尚不存在的输出目录。默认报告位于 `integration/artifacts/local/kafka-three-service-smoke.json`。

```bash
python3 -B integration/tools/acceptance/kafka_smoke.py \
  --go-parser chain-parser-go/bin/fixture-parser-go \
  --rust-parser chain-parser-rust/target/debug/fixture-parser-rust \
  --router dex-router/target/debug/dex-router \
  --out integration/artifacts/local/router-rebuild
```

### Kafka 解析器接管期间的跨链报价

给上面的 `kafka_smoke.py` 命令加 `--takeover-load`，另选未创建的输出目录。需要两种解析器的夹具构建和普通 Router。本模式在临时目录生成带完整协议状态的 V2 六池和 Raydium 单池快照，按同一整秒设置各主备的区块时间。先暂停 Go 主节点，再在 Router 空目录恢复后强制终止 Rust 主节点。每次接管期间每批在两个 Router 对另一条链各发一次 ExactIn 和 ExactOut，按批次调整滑点以区分请求。每批前后读取故障链状态。两端都保持旧代的完整批次至少要有两批，末批结束时两端都要指向同一个新代。

在采集完成后运行以下命令，目录参数指向这次采集输出。

```sh
python3.11 -B integration/tools/acceptance/kafka_takeover_audit.py "$OUT" --output "$OUT/audit.json"
```

审计按请求编号匹配服务端 FAST 日志，核对金额、快照、视图、图版本和实际计算阶段。分组统计不含故障前基准。六池样本枚举无环路径，用含费储备比和首跳整数舍入校验最优金额。Raydium 样本从金库余额扣除留存费用后按整数规则复算。报告同时保留搜索预算耗尽次数。结论仅适用于固定数据与采样时段，不证明其他池的最优性或生产故障域可用性。

### 生产连接本地复验

先构建三份正常服务二进制。在仓库根目录使用 Python 3 运行以下命令。需要 Docker、OpenSSL 及所用 PostgreSQL 和 Kafka 镜像。夹具为每个角色生成独立临时证书，服务仅在宿主回环地址可达。

```bash
python3 -B integration/tools/acceptance/tls_authority_fixture.py
python3 -B integration/tools/acceptance/parser_tls_process.py \
  --go chain-parser-go/bin/chain-parser-go \
  --rust chain-parser-rust/target/debug/chain-parser-rust \
  --router dex-router/target/debug/dex-router \
  --output integration/artifacts/local/parser-tls-process.json
```

基础设施用例检查客户端证书、服务端主机名和 Kafka topic 权限。三进程用例使用受控 RPC 推进两个 owner，核对 Router 读取到相同的前后两次提交引用。Solana 受控来源使用已有的 [固定 Bank 样本](#首批链区块解析窗口)。现场发布和独立故障域按解析阶段退出条件另行验收。

给三进程命令加 `--owner-http-mtls` 并选择新的输出文件，可同时复验 Parser 的私有 HTTPS 状态入口。用例核对客户端证书、主机名和 Bearer 校验，再核对 Router 从两个 HTTPS owner 冷启动读取 Bootstrap 并消费 Kafka 后继提交。Router 对外接口沿用本机 HTTP，同行检查点使用独立的请求凭据。

gRPC 联验在相同的三进程配置上加 `--state-control-probe <探针路径>`，并选用新报告文件。先执行 `go -C chain-parser-go build -o /tmp/xone-state-control-probe ./test/cmd/state-control-probe` 构建探针。用例比对 gRPC 水位、检查点与 HTTPS 快照引用及 Kafka 游标，检查 TLS、令牌和旧代际拒绝，再验证 Router 从 gRPC 检查点恢复。受控 Rust RPC 用例检查缺少版本化任务来源时的拒绝。

给 HTTPS 联验命令加 `--router-peer-mtls` 并选择新输出文件，可验证 Router 同行恢复。冷启动 Router 只配置私有 HTTPS 同行，必须通过同一 Kafka 日志核验其检查点。停止同行后推进两个 owner，检查新 Router 继续消费与 owner 一致的提交。

## 本地 Compose 与初始化

```bash
# 在 xone 目录执行
make -C integration compose-prepare
docker compose -f integration/compose/compose.yaml up --build
docker compose -f integration/compose/compose.yaml down
```

`compose-prepare` 在 `integration/compose/.runtime/` 生成三个权限为 0600 的服务配置，写入共享的本地开发凭据。解析器沿用开发配置中的主网 RPC 和池目录。Compose 使用各服务自己的 Dockerfile，仅将端口发布到本机回环地址。

数据库初始化源为 `postgres/schema.sql`，操作手册位于 `runbooks/`。所有跨服务配置、准备脚本和测试资源均由 integration 管理。

完整本地开发范围复验入口为 `make -C integration full-local-acceptance`，包含三个服务check、原离线三进程流程、真实PG/Kafka事务/崩溃边界、多副本接管，以及Kafka/HTTP两种重组场景。它仍不表示生产准入。


`make -C integration reorg-journal-test` 专门运行新增重组回归：真实PG/Kafka + 双合成RPC/双路由副本，再运行显式HTTP开发profile。它检查scope撤销、两次多块重组、undo保留、源分歧/重启、合格HEAD_FIRST，以及Kafka屏障后reader故障续已应用cursor。证据为 `artifacts/local/reorg-smoke.json`、`reorg-http-smoke.json` 和 `reorg-reader-recovery.log`。合成RPC不代表已验证真实链或来源故障域独立性。


重组验收现同时运行限定V2规范化事实与隔离Go analytics Job：稳定事实ID及Protobuf BE32、真实Kafka prepared崩溃恢复、只读消费者不fence owner、OHLC更正、删除修订、重启幂等、HEAD_FIRST历史缺口及复杂Swap毒消息隔离。新增专项报告 `artifacts/local/analytics-journal-smoke.json` 含6项进程检查，完整汇总字段 `analytics_journal_scope_passed`。Job运行契约见 `../docs/protocols/normalized-facts-and-analytics.md`。

## 配置与调试边界（2026-10-26）

服务读取单个环境配置文件，不再准备 manifest 或服务目录下的开发凭据文件。验收工具通过 `tools/acceptance/configuration.py` 生成临时 config-test.yaml，将本次 API token 写入该临时文件并设置0600权限。集成运行结束后临时目录清理。

`fixture-test` 和 Kafka 合成样本测试显式选择 `fixture-parser-go` / `fixture-parser-rust`；这些程序通过 `--fixtures` 加载测试样本。RPC 重组及 V3 测试中的 Go 服务仍运行正式二进制，Solana 配套状态由独立调试入口提供。正式 Docker 镜像只带服务二进制和环境配置，不带样本和调试程序。

`compose-prepare` 只生成普通 RPC 服务的单文件配置和集成认证值；启动前需填写容器可访问的 RPC 地址与池目录。公共协议只从 `common/protoc` 引用，生成一致性检查也由那里执行。

路由器访问受保护的解析器时，在 `journal.source_auth_tokens` 中按 owner HTTP 基地址配置上游 token；它与路由器自身的 `api.auth_token` 独立。未配置的上游请求不发送 Authorization。集成工具会显式填入本次临时凭据。

### V3解析及兑换量专项

`make -C integration v3-quote-test` 使用单文件环境配置、正常Go RPC入口、显式Rust调试样本入口和两个完整路由副本，在专用PG/Kafka下验证V3状态读取、双方向/跨tick、空流动性、缺tick/code身份错误、HEAD_FIRST、多块重组/重启和容量拆单。该目标同时运行 `v3-differential-test`：264个固定官方SDK样本、2种共享池顺序和2个候选发现回归。脚本不把合成RPC结果称为真实链余额差分。

`v3-reference-refresh` 是显式联网参考重建入口，使用固定SDK依赖锁，仅安装到隔离runtime。普通构建/测试读取固定参考数据。证据为 `artifacts/local/v3-differential.json` 与 `v3-three-service-smoke.json`，完整汇总新增 `v3_quote_scope_passed`；生产门槛保持关闭。


### 多DEX/不同版本专项

`make -C integration multidex-quote-test` 将6种明确profile（Uniswap V2/V3、Pancake V1/V2/V3、Sushi V2）放在同一合成EVM canonical状态，通过正常Go RPC入口、真实专用PG/Kafka和两个完整路由副本验证版本特有身份/费用/layout、完整receipt、reorg、错误code/LM暂停与恢复。另一Solana样本通过显式调试入口提供，不冒充真实Solana协议上线。

`multidex-differential-test`运行372个新增官方SDK/源码不变量参考样本；`multidex-reference-refresh`才显式联网重建固定参考，普通测试不下载依赖。新证据为 `artifacts/local/multidex-differential.json`、`multidex-three-service-smoke.json`，汇总字段 `multidex_quote_scope_passed`。协议与未实现版本单列于 `../DEVELOPMENT_PROGRESS.md#protocol-coverage`。


EVM完整块现已校验标准receipt 0–4及legacy post-state的`receiptsRoot`。`receipt-root-test`运行service-local独立向量与异常专项；`receipt-root-quote-test`运行专用PG/Kafka双副本共享删尾/共识字段故障；`receipt-root-evidence-check`检查本轮来源与30范围回归绑定。普通测试读取固定参考数据，不执行Node或下载依赖；只有`receipt-root-reference-refresh`显式安装锁定的EthereumJS依赖并重建12组向量及11个合成进程fixture根。该校验依赖RPC声明的区块头承诺，独立区块头/共识验证仍未完成。
### Multi-chain quote and failover window

Use `joint-quote-window` to collect one timeline from already running Parser and Router instances. Launch the approved peak input, logging, compaction, and replica-failover scenario separately. Keep the capture on the machine that owns the supplied PIDs. The collector continues issuing quote requests while it waits for a declared process to exit. Quote and resource results for that phase are scored from the first observation of the exit. A recovery time measures the first valid quote after that observation.

```bash
make -C integration joint-quote-window \
  JOINT_QUOTE_PLAN=/path/to/window-plan.json \
  JOINT_QUOTE_OUTPUT=/path/to/window-evidence
```

The process environment supplies `XONE_API_TOKEN`. Keep the token out of the plan and evidence files. The output directory receives `joint-quote-samples.ndjson` with per-request and process observations, and `joint-quote-report.json` with phase verdicts and distributions. Use a new output directory for a repeat. The check reports `productionReady: false` and leaves deployment eligibility to the full release audit.

The JSON plan contains these fields.

| Field | Contents |
|---|---|
| `routers` | A map from names to Router base URLs. |
| `pids` | A map from role names to the actual Parser and Router PIDs. RSS comes from the OS and CPU percentage is the process CPU-time change over the sampling interval. |
| `workers`, `request_timeout_ms` | Maximum concurrent requests and per-request deadline. |
| `cases` | A map from case IDs to `{"request": {…}, "oracles": […]}`. Each request uses the normal `EXACT_IN` or `EXACT_OUT` contract and explicit `FAST` or `VERIFIED`. Include multiple chains. |
| `phases` | Ordered records with `name`, `router`, `duration_ms`, `interval_ms`, and `rules` keyed by case ID. A fault phase also specifies `fault_process` from `pids` and `fault_wait_ms`. First observe that process running in an earlier phase. |

Each case rule supplies the approved `p99_ms`, `max_snapshot_age_ms`, and `clock_skew_ms`. Select `availability` as `serve`, `withdrawn`, or `recover`. A `serve` or `recover` rule also supplies `min_success_ratio`, and `recover` supplies `max_recovery_ms`. A `withdrawn` case expects explicit state-readiness refusal. The optional `snapshot_floor` specifies minimum `writer_epoch`, `canonical_epoch`, `online_generation`, or `number_or_slot` to reject old authority. Add `min_baseline_matches`, `min_oracle_matches`, and `max_oracle_gap_atoms` when the run requires those quality comparisons.

Set `min_snapshot_advances` on serving and recovery cases to require forward block or slot observations within the phase. The report records advancements and rejects authority regression across phases. A higher canonical epoch permits a replacement at the same or a lower height.

A phase can set `resource_limits` by process name. Each entry can set `min_samples`, `p99_cpu_percent`, and `max_rss_kib`. CPU thresholds apply to the measured sampling intervals and can be above 100 for a multi-core process.

A phase can set `load_per_round` to add concurrent requests for selected case IDs. The same worker limit applies to all requests, and the phase report includes separate load outcome counts and latency. Define distinct requests as separate case IDs when measuring compute pressure from quotes that cannot reuse the same cached result.

Set `max_compute_capacity_rejections` on a phase to bound the increase in Router rejection counters for `chain`, `process`, or both. A phase with such a limit fails when the counter cannot be read, decreases, or exceeds the configured maximum increase.

Each oracle entry pins a reference artifact with `evidenceFile` and its byte-level `evidenceSha256`. The artifact supplies `requestSha256`, the full `snapshotRef`, `scopeSha256`, `basis`, `bestAtoms` as a decimal string, and `retainedPaths` in candidate order. Each path uses the wire `Edge` fields `pool_id`, `protocol`, `zero_for_one`, `to`, and optional `from_token`. Generate the paths and objective using the independent contract, program, or exhaustive grid for the case. The collector recomputes the ordered path digest and matches the request, snapshot and scope before recording a gap. Use `raw` for the gross objective, `net` for the published complete net amount, or `evaluated-execution-fee` for the signed objective based on the disclosed execution costs. The latter binds fee scope, unit and valuation revision. Single-route baseline comparisons report their raw or evaluated-execution-fee basis.
For quotes with up to 16 retained paths, Router includes `quality.retainedAllocationPaths`. The collector validates the path order digest and keeps the paths with the sample so the same candidate set can be fed into the independent oracle.

`tools/acceptance/v2_small_quote_oracle.py` accepts a quote request, one joint sample, and an independently pinned Parser snapshot for standard Uniswap V2, SushiSwap V2, and Pancake V2 pools. It compares up to eight retained routes at full supported atomic amounts when the quote permits one route per allocation. With splits enabled, it exhausts up to 32 ordered atoms, including off-grid splits and ordered shared-pool depletion. The raw oracle artifact records the best allocation and can be pinned in a later run at the same snapshot.

When a retained pool uses `uniswap-v2-complete` or includes complete BSC Pancake V2 swap state, the oracle verifies the `xone-retained-v2-pool-state/2` digest over every retained pool in pool ID order. Pricing uses reserves. Settlement uses the actual token balances and checks the fee-adjusted invariant before updating shared reserves. A failed full-state digest cannot fall back to the reserve-only digest.

The independent five-pool test enumerates paths before Router candidate selection. It compares both directions and both quote modes with one or two candidates. The seven-pool test also compares three branches sharing a prefix or suffix. Its independent enumerator checks all ordered splits of 32 and 53 atoms. The larger case measures the difference between heuristic selection and exhaustive search. The Python oracle's 32-atom limit for exhaustive split checks still applies. Set the optional output paths to new files to retain the requests, snapshots, responses and independently calculated amounts. Run from the repository root.

```sh
out=$(mktemp -d "$PWD/integration/artifacts/local/graph.XXXXXX")
(
  cd dex-router || exit 1
  XONE_SMALL_GRAPH_OUTPUT="$out/full.json" XONE_THREE_GRAPH_OUTPUT="$out/three.json" XONE_PANCAKE_ORACLE_OUTPUT="$out/pancake.json" \
    cargo test --locked -p xone-quote-api --test search_policy --test pancake_v2_swap -- --nocapture
)
```

The five-pool comparison measures the loss from pruning a path in this fixture. The Pancake cases compare ordered allocations within the retained paths. Neither result establishes global optimality on other graphs.

Alternatively, a case can set `v2_oracle_snapshot` with `evidenceFile` and `evidenceSha256` for the independently pinned Parser snapshot. The collector runs the oracle when the unpriced quote matches that snapshot and the case has no matching precomputed evidence. Local oracle time is excluded from the measured request latency.

For a shared V2 quote, the same pinned snapshot enables ordered replay of every step against the updated pool balances. Set `min_shared_v2_replays` to require replay coverage. The collector records these results in `sharedV2Oracle`. Missing paths, a missing pool digest or a different snapshot cannot earn coverage.

Use `min_shared_v2_matches` and `max_shared_v2_gap_atoms` for the separate raw amount comparison. It keeps all selected branches active and exhausts positive integer splits on unpriced prefixes and suffixes with disjoint pools. It covers up to eight branches. With exactly three ExactOut branches the oracle checks up to 512 total branch output atoms and 130,305 allocations. All other cases allow 128 total branch input atoms for ExactIn or output atoms for ExactOut, and 10,000 allocations. Priced, overlapping, DAG and over-budget plans remain eligible for replay only. This comparison leaves ordinary oracle counts unchanged and makes no claim about other branch sets or global optimality.

For full-size split quotes, use `--grid` on the standalone oracle or set `grid: true` in the snapshot pin. The resulting `raw-grid` basis evaluates every admitted ordered allocation on the advertised grid within the oracle's work limit. The collector compares this basis only when the returned allocation is itself on the grid.

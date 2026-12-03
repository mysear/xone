# Solana 公开来源、构建与原生重放技术契约

## 2026-11-28 固定快照复验

从仓库根目录恢复部署目录和此次采集的文件。账户、Clock 和 ProgramData 来自同一次 finalized RPC 读取。报价和独立原 SBF 执行均使用卖出 1,000,000 个 WSOL 最小单位。

| 池 | Slot | USDC 到账最小单位 |
| --- | ---: | ---: |
| Raydium CPMM | 474,982,169 | 70,086 |
| Raydium CLMM | 474,981,912 | 70,255 |
| Orca Whirlpools | 474,982,187 | 70,241 |

Raydium CLMM 使用当前 tick 附近三个连续数组。完整窗口的数组 `-26760` 在 tick `-26738` 有挂单，rewards 配置拒绝了该窗口。原程序复演保留完整采集账户。

```sh
source_dir=integration/test/source/deployment-catalog
for name in eight-chain-deployments solana-bank-recapture; do
  tar -xkf "$source_dir/evidence/$name-2026-11-28.tar.gz"
done
catalog="$source_dir/recapture-2026-11-28.JK5g7GVQ/catalog.json"
bank_directory="$source_dir/solana-rebuild/recapture-2026-11-28"
output=$(mktemp -d "$PWD/integration/artifacts/local/solana-recapture.XXXXXXXX")
tool=integration/tools/acceptance/r01_public_catalog_solana_process.py
python3.11 "$tool" run --catalog "$catalog" --bank-directory "$bank_directory" \
  --clmm-window nearest-three --output "$output"
for label in cpmm clmm orca; do
  python3.11 "$tool" verify-recorded --catalog "$catalog" \
    --bank-directory "$bank_directory" --result "$output/$label/result.json"
done
XONE_SOLANA_PROCESS_RESULTS="$output" python3.11 -m unittest discover \
  -s integration/tools/acceptance/tests -p test_r01_public_catalog_solana_process.py
```

`solana-bank-recapture-2026-11-28.tar.gz` 的 SHA-256 为 `22f4bc4c5f749078a3e47276b8237bcef3761385406066c226408bebb2f6d4aa`。这次采集证明上述三个池在受控回放中的 Parser、Router 和原程序一致性。历史共识证明和原有执行银行夹具仍独立验收。

`run --quote-only` 在同一批输入上验证免地址双向 ExactIn 和 ExactOut。ExactIn 每个方向输入 1,000,000 个最小单位，反向 USDC → WSOL 的原 SBF 输出分别为 14,090,976、14,222,384、14,225,168。ExactOut 每个方向买入 15,000 个最小单位，三个池的正向所需输入分别为 213,949、213,508、213,549，反向所需输入分别为 1,059、1,056、1,056。命令在每个方向校验区块哈希、池路径和报价金额，逐项响应记录在本次生成的 `result.json` 中。

`live-quote` 读取最新 finalized 主网账户，让三个池同时进入常规 Parser 和 Router 的交易池图，并在同一个已发布的快照验证双向 ExactIn 和 ExactOut。默认直接校验和读取两份入库归档中的部署身份与固定账户，再按当前池状态选取 tick 数组。报价复验使用 Python 和已编译的 Parser、Router。命令退出时删除本次提取的清单、配置、日志和状态目录。可通过 `--catalog` 和 `--bank-directory` 指定已提取的验收输入。

```sh
python3.11 -B integration/tools/acceptance/r01_public_catalog_solana_process.py live-quote
```

为同一命令添加 `--cross-dex` 可复验 USDT ↔ USDC 经 WSOL 桥接的两跳报价。该范围包含 Raydium CPMM 的 WSOL/USDT 池与 Orca Whirlpools 的 WSOL/USDC 池。双向 ExactIn 和 ExactOut 均校验两跳池顺序、快照及金额。每个方向限制一跳均返回 `NO_ROUTE`。

使用 `--cross-dex clmm` 可让 Raydium CLMM 的 WSOL/USDC 池参与同一双向两跳报价复验。

使用 `--cross-dex both` 可将 CLMM 与 Orca 同时入图。两个方向和两种报价模式均校验 `quality.candidatePoolIds` 覆盖三个池，并核对最终选择的两跳池顺序。

添加 `--advanced-clmm --cross-dex both --refresh-count 1` 可复验同时包含奖励、限价单和扩展 bitmap 的 CLMM 池。验收使用七个相邻 tick 数组，并在刷新前后核对三个池及双向两跳报价。单独添加 `--advanced-clmm` 可复验同币对的双向单跳报价。

启动本地前端后，给 `live-quote` 添加 `--browser-check` 可用 Chrome 复验同一 finalized 快照的池表、池路径、金额和双向免地址请求。与 `--cross-dex both` 一起使用时，还会验证一跳限制在两个方向和两种报价模式下的页面提示。Node 可通过 `PLAYWRIGHT_MODULE` 加载 Playwright。

添加 `--refresh-count N` 可让同一个 Parser 进程等待指定次数的定时 HTTP RPC 刷新，并在每个新快照校验报价、在线代次、journal 游标与 writer epoch。`--verify-refresh` 等同于 `--refresh-count 2`。两种写法均可与重启和独立区块头复验一起使用。

添加 `--restart-parser --witness-endpoint https://solana-rpc.publicnode.com` 可复验 Parser 停机撤回和原状态目录重启。这两个参数可与 `--cross-dex` 一起使用。停机期间，Router 对两个方向的 ExactIn 和 ExactOut 均返回 `503 CHAIN_NOT_READY`，重启后在更晚的 finalized slot 恢复同范围双向报价。第二家 RPC 核对停机前与恢复后的区块哈希、父块哈希和区块时间。

以下命令复验七数组 CLMM 与另外两个池的主备 RPC 切换、定时刷新、原目录重启和源 WAL 回放。代理先只允许主 RPC，随后让两路都返回 503，确认 Router 撤回报价，再启用备用 RPC。独立的第三家 RPC 核对每次发布的 finalized 区块头。

```sh
cargo build --manifest-path chain-parser-rust/Cargo.toml --locked \
  --bin chain-parser-rust --bin source-evidence-rust
cargo build --manifest-path dex-router/Cargo.toml --locked --bin dex-router
python3.11 -B integration/tools/acceptance/r01_public_catalog_solana_process.py live-quote \
  --endpoint https://docs-demo.solana-mainnet.quiknode.pro/ \
  --fallback-endpoint https://api.mainnet-beta.solana.com \
  --witness-endpoint https://solana-rpc.publicnode.com \
  --cross-dex both --advanced-clmm --verify-rpc-failover \
  --refresh-count 1 --restart-parser \
  --source-evidence-bin chain-parser-rust/target/debug/source-evidence-rust
```

`--source-evidence-bin` 在报价验收结束后停止 Parser，再使用同一状态目录离线回放每个已验收快照的原始 RPC 读取。工具逐项比较完整区块引用和池状态；开启切换时也核对 WAL 记录的主备来源。结果的 `source_wal` 列出每次发布对应的读取序号、来源摘要和快照摘要。

### 主网 finalized 交易补扫

为 `live-quote` 加上 `--history-pages 2`，常规 Parser 会在临时状态目录中启动历史 worker，并把已提交的页归档至本地 HTTP 对象服务。命令从首次在线报价后的 finalized 水位开始测量，记录新增槽位、连续历史覆盖、剩余缺口、归档页数、实际 worker 时间份额与用时。待补范围出现后和观测结束时，常规 Router 各验证双向 ExactIn、ExactOut。

```sh
python3.11 -B integration/tools/acceptance/r01_public_catalog_solana_process.py live-quote \
  --endpoint https://docs-demo.solana-mainnet.quiknode.pro/ \
  --history-endpoint https://api.mainnet-beta.solana.com \
  --witness-endpoint https://solana-rpc.publicnode.com \
  --cross-dex orca --history-pages 2
```

复验需要已编译的 Parser 和 Router。独立 RPC 核对创世哈希、归档页的 finalized 锚点、产出槽位及每个槽位的有序主签名。报告同时核对 Parser 的归档回执与原始页和清单的 SHA-256。命令可验证 1 至 8 个连续归档页。达到测量期限或在线状态被撤回时，输出已验证的部分和剩余缺口，退出码为 1。退出时删除本次状态与对象。测量范围是这次观察窗口的 finalized 交易与元数据。原生历史 Bank 和长时间容量验收另行进行。

`--history-endpoint` 对本次运行设置 `history.solana_rpc_urls`，可按历史主备顺序重复传入。归档页的来源摘要须对应历史列表中的端点。`--fallback-endpoint` 可继续为在线 Parser 设置备用 RPC。

`--history-parallel-pages` 接受 1–32，默认 1，控制每轮同时读取的历史窗口数和并行上传的已落盘归档数。报告的 `parallel_pages` 是配置上限，每次观察的 `replay_parallel_pages` 是回补读取当前上限，`running_pages` 是已领取的在途页数。回补在多页同时超时或限流时收缩，连续两批按当前上限成功提交后增加一页。队列按本地限额预留每页及边界的空间，默认 64 MiB 至多容纳三个完整预留。测试 16 页时可用 `--history-archive-max-bytes 335544320` 给批次及边界预留空间，最终值由报告的 `archive_max_bytes` 核对。持久化按槽位顺序复核相邻边界，每份归档通过读回验证并写入回执后才释放本地页。

`shared_closing_head_reads` 是当前 Parser 进程在该链上累计复用的关闭检查轮数，每复用一次节省一轮三次 RPC。只有在请求发出前完成取证且绑定同一来源和锚点的页才能共享。

可重复指定 `--history-endpoint` 检查多来源回补。报告的 `verified_sources` 按配置顺序列出每个来源的指纹，以及独立见证过的连续归档前缀中由该来源提供的页数、覆盖槽位、出块槽位和交易数。没有进入连续归档前缀的来源显示为零。采用不同服务商的端点可以检查归档来源的分布，故障域独立性还需单独验证。

配置多个可用历史 RPC 时，批内各页轮流选择首个来源，每页分别保留来源一致性和失败切换。可用 `--history-rpc-read-timeout-ms 15000` 为本次验收设置每页含备用源的总读取期限，报告核对 Parser 生效的 `rpc_read_timeout_ms`。在线报价与归档期限仍由各自配置约束。

使用有独立资源配额、主机名与在线源不同的历史 RPC 时，可加 `--history-dedicated-rpc-pacing`。此模式同时要求 `--history-endpoint`。补扫中本地队列、处理工作和归档仍计入 worker 预算，等待读取历史 RPC 的时间可抵扣当轮工作所需的冷却。`dedicated_rpc_pacing` 和采样中的 `last_work_ms`、`last_turn_elapsed_ms`、`cooldown_ms` 记录实际生效的调度。

可在历史补扫联验命令中加入 `--history-witness-transaction-metadata`。独立 RPC 会读取完整交易，比较交易消息、手续费、执行状态及计算单元。报告按区块保留独立见证响应的 SHA-256。

加入 `--history-capacity-seconds 90` 可观察持续积压下的补扫速率。窗口从历史连续水位落后于 finalized 且没有预先完成的离散覆盖时开始，支持 30–300 秒。可加 `--history-capacity-backlog-slots 150`，先通过 Parser 的历史控制接口暂停补扫，在线水位继续推进。达到所设的最小积压后恢复补扫并开始计时。初始积压范围为 1–1,000 槽，达到门槛前最多等待 300 秒，等待时间不计入容量窗口。

容量模式把 `--history-pages` 作为通过验收所需的最少归档页数。采样结束后，从最早槽位独立核对 Parser 已返回归档回执、且未超过结束时持久化水位的连续页。临时 HTTP 对象服务的总配额为 8 GiB，报告通过 `archive_object_max_bytes` 给出实际配额。`archive_max_bytes` 仍是 Parser 的本地配额。普通归档联验的对象服务配额为 256 MiB。

报告从同一起止采样扣除初始水位和覆盖，分别给出 finalized 推进、连续持久化和独立核对后的速率。只有完整窗口保持积压、finalized 继续推进且已核验速率更高时，才输出预计清空剩余积压的时间并通过容量门槛。容量不足时仍输出观测报告，退出码为 1。

发布构建容量复验用锁定依赖编译两个常规进程。

```sh
cargo build --locked --release --manifest-path chain-parser-rust/Cargo.toml --bin chain-parser-rust
cargo build --locked --release --manifest-path dex-router/Cargo.toml --bin dex-router
```

在容量命令中传入 `--parser-bin chain-parser-rust/target/release/chain-parser-rust` 和
`--router-bin dex-router/target/release/dex-router`。容量报告的 `executables` 记录两份二进制的
字节数和 SHA-256。脚本在进程启动前和测量结束后复核文件摘要。
`resources` 记录该容量窗口内两进程的 CPU 秒、平均占用核数、RSS 采样峰值与有效采样数。
CPU 增量要求窗口两端都有读数，缺失时显示为空。

### 主网归档空盘恢复

在同一个命令里加 `--verify-history-restore`，即可将 `--history-pages` 指定数量的连续见证归档导入空盘 Parser。验收启动独立的 Parser 和 Router，复用本次对象服务，并暂停新 Parser 的历史 worker。先提交一份摘要错误的清单并核对覆盖仍为空，再按每批最多 64 MiB 的原始页字节提交有效清单。重复提交须新增零页。

空目录阶段先阻断冷 Parser 的所有当前状态 RPC，保持旧归档对象可读。验收核对各在线端点确实收到请求并拒绝、对象清单摘要匹配，以及冷 Router 返回 `503 CHAIN_NOT_READY`。解除阻断后，先核对较新的 finalized 基线和 FAST 报价，再导入归档。

报告的 `history_restore` 记录阻断时的证据、当前源恢复耗时、每批导入耗时、覆盖区间及重启报价。测试停止冷恢复 Parser，确认 Router 撤回报价。重启后从同一目录读取全部归档回执，与已见证的原始页和清单摘要核对，并在新 writer epoch 验证报价。归档数量不足或恢复检查失败时保留报告并以状态码 1 退出。这个检查使用本机对象服务和真实主网归档。

### 主网停机恢复

`live-quote --offline-seconds 3600` 使用真实计时关闭 Parser 和 Router。计时结束后，先用空状态启动 Router 并核对未就绪时的报价拒绝，再用原状态启动 Parser。报价恢复时历史暂停。验收从 Parser 的有界 journal 读取停机前最后一次提交和重启后首份基线，按两个槽位核对缺口边界。恢复报价与下一份 finalized 快照的双向 ExactIn、ExactOut 均须披露该缺口。需指定与在线及历史来源均不同主机的 `--witness-endpoint` 核对 finalized 块。标准错误输出两服务均已退出后的计时标记，标准输出的最终 `outage` 报告包含实际停机时长、journal 锚点、缺口、首个基线和首笔 FAST 时间、后续报价以及二进制摘要。

同时指定 `--history-pages 2 --history-endpoint <历史 RPC>` 时，历史暂停状态跨重启保留，首笔报价通过后恢复历史 worker。常规归档门槛之外，见证过的连续归档必须实际进入本次停机缺口。报告的 `verified_outage_pages` 和 `verified_outage_slots` 分别记录相交页数和缺口内的覆盖槽位；补扫期间及之后继续核对在线代次和报价，同一在线快照的报价应相同。

本目录定义公开 ProgramData 的部署身份绑定、完整 SBF 编译产物比较、sourcebank 输入格式及原生重放验收规则。资格必须由验证器根据原始字节和新的本地执行重算，不能从保存的 passed/status 字段取得。

## 原部署 SBF 执行

`r01_public_catalog_solana_bank.py` 直接加载原 catalog 固定的完整 ProgramData payload，包括所有 allocation padding。它按 Program 地址推导 ProgramData PDA，核对 Program 指针、loader owner、executable 标志、upgrade slot/authority、完整 payload SHA-256；再从一次新的 finalized `getMultipleAccounts` 保存 Program、ProgramData、池、vault、mint、Clock、tick arrays 等账户。同一次读取的 Clock.slot 必须等于 RPC context.slot。

运行环境是公开 solders 0.29.0 的原生 LiteSVM：真实 SBF 解释/执行、Solana transaction processor、CPI 与账户状态存储。**它不是从原始 ledger/snapshot 恢复的完整 Agave `Bank`，没有原 Bank hash/祖先链/历史 feature set 证明。** `sourcebank.json` 是公开 RPC 账户快照的输入清单，不是原生 validator snapshot。源码是否匹配不影响该原 SBF 执行的独立 authority。

从公开 RPC 保存的原 classic SPL Token 程序 ELF 替换 LiteSVM 默认 Token 程序；Memo 也使用采集的原程序。三项均使用真实池/vault/配置/观察状态，只在本地注入固定种子的 payer 及两个明确列出的 Token 账户。输入账户本地资助，输出账户从 7 个最小单位开始；收款 owner 与 payer 不同。WSOL 输入账户同时带正确 native reserve/lamports。没有用户私钥，没有向公链提交交易。

| 部署 | 新账户快照 slot | 输入最小单位 | 收款净增（最小单位） | CU | 滑点反例错误码 |
|---|---:|---:|---:|---:|---:|
| Raydium CPMM / WSOL-FUSE | 466416447 | 1,000,000 | 337,524,356 FUSE | 25,070 | 6005 ExceededSlippage |
| Raydium CLMM / WSOL-USDC | 466415607 | 1,000,000 | 90,091 USDC | 47,904 | 6018 TooLittleOutputReceived |
| Orca Whirlpools / SOL-USDC | 466415621 | 1,000,000 | 90,094 USDC | 29,833 | 6036 AmountOutBelowMinimum |

每项先将 minimum output 设为 u64::MAX：要求指定滑点错误码，两个用户 Token 账户、两个 vault、池状态完全回滚。随后 minimum=1 执行成功：从原始 SPL Token 账户字节计算净收款，并核对 input -amount、input vault +amount、output vault -net 的守恒和实际 Token CPI。手续费不会凭预填字段计算。证据保存签名交易字节、账户顺序/权限、原指令 bytes、完整日志/CU、原始 before/after 账户。

- CPMM 输入：`cpmm-sourcebank-correct/sourcebank.json`；结果：`cpmm-native-execution.json`。
- CLMM 输入：`clmm-sourcebank/sourcebank.json`；结果：`clmm-native-execution.json`。
- Orca 输入：`orca-sourcebank/sourcebank.json`；结果：`orca-native-execution.json`。
- `runtime-lock.json` 将实际 native library 与官方 PyPI wheel 的声明 SHA-256 及原文件绑定；安装只在 workspace 的 `integration/artifacts/local/r01-solana-rebuild/python`。

独立验收必须重新运行原 VM，不能只读取结果 JSON 的 passed/verified 字段：

```sh
python3 integration/tools/acceptance/r01_public_catalog_solana_bank.py verify \
  --sourcebank integration/test/source/deployment-catalog/solana-rebuild/cpmm-sourcebank-correct/sourcebank.json \
  --evidence integration/test/source/deployment-catalog/solana-rebuild/cpmm-native-execution.json
python3 integration/tools/acceptance/r01_public_catalog_solana_bank.py verify \
  --sourcebank integration/test/source/deployment-catalog/solana-rebuild/clmm-sourcebank/sourcebank.json \
  --evidence integration/test/source/deployment-catalog/solana-rebuild/clmm-native-execution.json
python3 integration/tools/acceptance/r01_public_catalog_solana_bank.py verify \
  --sourcebank integration/test/source/deployment-catalog/solana-rebuild/orca-sourcebank/sourcebank.json \
  --evidence integration/test/source/deployment-catalog/solana-rebuild/orca-native-execution.json
```

此命令核对 RPC 原始 HTTP body hash 与解析对象、文件 pins、部署绑定、runtime pins，然后新建 LiteSVM 再执行两笔交易，要求保存结果与新重放逐项完全一致。修改保存的净收款或仅写 `historical_original_bank_verified=true` 不能通过。无网络重放。

这三例限于当前池的小额 classic Token swap。没有声称 Token-2022 transfer fee/hooks、所有 tick crossing、流动性/奖励/管理指令或完整协议状态空间已验收。

## 源码与编译环境定位

四个旧候选及其失败报告全部保留，见 `baseline-audit.json` 与原 `solana-verifiable/`。`builds/` 中六份完成实编的比较结果均为 matched=false；数值和原始日志用于独立复核。

| 程序 | 构建样例的公开 commit | 编译目标与环境 | 编译文件 bytes | 第一个真实差异 |
|---|---|---|---:|---:|
| CPMM | 3d69122790e97cd6aff24e8ba95940793773f58c | Rust 1.89 / platform-tools v1.52；官方 Linux 原始 SBF sysroot；macOS native host | 749848 | 2332 |
| CLMM | 6d7a0f82d2f293c553c69aaf943377367c6c4cc6 | Rust 1.89 / platform-tools v1.52；官方 Linux 原始 SBF sysroot；macOS native host | 1498416 | 988 |
| Orca | cc683ec92acb5e7606caa3d8e514d9383e9c7c11 | Rust 1.79 / LLVM18 / v1.44，mainnet + 默认 whirlpool-entrypoint；Linux SBF sysroot；macOS native host；Cargo1.89 解析原 lock | 1495896 | 1450 |

表中三份比较报告的逐字节观测为：**完整 ELF header、完整 `.rodata`、`.dynamic`、`.dynsym`、`.dynstr`、`.shstrtab` 及所有 section 长度一致；`.text`、`.data.rel.ro`、`.rel.dyn` 存在真实差异，matched=false。** 源码 identity 的 authority 为 candidate，不能根据这些相同项推断全部源代码或语义已等价。

实际发现与实验证据：

1. CPMM 部署中有 `InitializeV2`；旧 f4b9b263 候选没有。公开 3d691227 含此实现，重建从旧 722640 bytes 收敛到 749848 bytes。API 保存的公开 commit 时间为 2026-11-01，而 upgrade 时间为 2026-10-31；公开发布时间不能被改写为部署构建时间，也不能凭时间关系排除后来公开的同一份源码。
2. CLMM 原 macOS v1.52 编译比部署多 8 bytes；原 `--remap-path-prefix=/Users/runner=/home/runner` 新编译完全没有改变产物，因为相关字符串来自已经编译的 sysroot。使用官方 Linux 原始 SBF rlibs 后完整 `.rodata` 和 ELF 长度一致，仍有真实 code/relocation 差异。
3. Orca 仓库官方 `scripts/setup.sh` 指定 Solana2.2.1；相应官方 SDK `install.sh` 固定 platform-tools v1.44，release 声明 Rust1.79/LLVM18。旧 v1.52 报告含 39 个 stack overwrite diagnostics，不能据此授予实际部署源码匹配资格。v1.44 的实编能够完成；Cargo1.79 会解析失败于原 lock 中 dev dependency 的 edition2024 manifests，故保留原始失败，使用 Cargo1.89 解析原 lock、保持 target rustc1.79。将依赖源路径通过编译器 `--remap-path-prefix` 映射为原相对 `src/...` 后，`.rodata` 和所有节长度一致。该命令属于公开输入上的定位实验，其 authority 不包括 publisher 精确原构建命令。
4. 这些步骤没有编辑上游源码/锁，也没有修改最终 ELF bytes 来凑 match。`llvm-objcopy --strip-all` 只按官方 SDK 标准构建后处理运行，随后比较它输出的**整个文件**；没有额外删 header、metadata 或尾部。
5. 另尝试完整 Linux host 编译：公开 Blink 在 workspace 从源码构建，官方 Linux rustc 的 `-Vv` 在公开 Ubuntu24.04 rootfs 下成功，但 Cargo 启动编译器子进程时遭兼容层 SIGKILL，日志有 clone3/线程退出相关未实现系统调用。该报告不构成完整 Linux native host 编译证据。混合 host 是否产生这些 code/relocation 差异属于未证明的原因假设。

`builds/` 保留实际命令、环境、源码/锁 pins、toolchain/library pins、日志引用、产物 SHA-256 和严格比较。`recipes/` 保存可重跑脚本；脚本使用已经存在的公共缓存，源档/官方 tool archive 的 acquisition receipts 在 `public/` 与原 `solana-verifiable/`。大工具、原生库、targets、registry/vendor 均只在 workspace 的 local cache；没有全局安装。

## 严格比较与隔离算法

`r01_public_catalog_solana_rebuild.py` 自己解析 ELF64 little-endian 的 SBF headers、program headers、section headers 和 string table，逐范围检查溢出/截断/重复 section name。它保存每节原始范围和 SHA-256，定位 machine、header、code、只读数据、relocations 等差异域。

接受源码重建的必要字节条件只有：

1. 实际编译文件的完整字节与 ProgramData payload 的同长前缀逐字节相等；
2. 该文件长度之后的 payload **每一个字节**都是零；
3. 编译文件、源码/lock、工具及命令 provenance 另行绑定。

section 一致或 diagnostic path 一致只用于隔离原因，不能升级资格。任何 header/metadata/指令/重定位差异均失败；不允许为了匹配而任意裁剪 artifact。`compare_artifact` 的 matched 只表示严格字节条件，没有授予源码 provenance 或历史 Bank 资格。

## Upgrade、buffer 与历史 Bank 边界

三项实际 ProgramData slot：CPMM463522946、CLMM459932378、Orca457152296。`public/*-upgrade-decoded.json` 保存原升级交易、buffer 地址、authority 与 logs；Orca upgrade 位于 Squads 的 inner instruction。第一次仅支持 v0 的 getBlock 请求遭遇区块内 v1 交易错误，原始失败响应保留；后续 v1 请求成功。

`public/*-buffer-summary.json` 与原交易文件保存有界的 buffer write 抽查。CPMM 最后一个 88 bytes write 到 offset749760，CLMM 最后一个 816 bytes write 到 offset1497600；已取得的对应切片全部等于当前完整部署 payload。Orca 的 429 原始失败和成功重试分别保留。抽查没有重建整个 buffer，也没有从 Write 指令中取得 compiler/source commit。不能把这条字节 provenance 当成源码证明。

原部署目录 slot466345524/531/538 与表中本地执行输入快照 slot 不同。实际公开 RPC 反例 `historical-minContextSlot-probe.json`：`minContextSlot=466345524` 返回 context.slot466417577。`minimumLedgerSlot` 观测为466298446，`getFirstAvailableBlock` 为0；区块可查不等于任意历史账户/bank 可选。

**历史原 Bank 的验收前置条件**：取得包含目标 slot 之前状态的真实 validator snapshot，配齐目标区间 ledger/shreds 与 cluster feature/epoch 环境，校验 snapshot/ancestor/bank hashes，恢复到原目标 Bank，再在隔离副本中执行原交易或受控分支并保留证明。公开 RPC 账户观测、升级/写入交易和原 SBF 的受控原生重放，均不能替代上述历史 Bank 证明。所有来源采集接口和构建依赖采用公共资料及开源软件，无私有供应商凭据前置条件。

## 证据清单格式与验收

`catalog-overlay.json` 按部署 id 关联独立 native execution evidence、source candidate comparisons 与各自 authority。`tool-inventory.json` 使用 catalog manifest 的 tools 记录格式，列出 acceptance 工具与测试的 SHA-256。`inventory.json` 定义本目录其余数据的逐字节清单；清单文件自身的哈希由其上层 catalog manifest 承诺。既有失败证据属于可核验输入，不得以状态字段覆盖。

```sh
python3 -m unittest discover -s integration/tools/acceptance/tests -p 'test_r01_public_catalog*.py'
python3 -OO -m unittest discover -s integration/tools/acceptance/tests -p 'test_r01_public_catalog*.py'
```

普通与优化模式都使用异常检查，不依赖会被 `-OO` 删除的裸 assert。新增反例涵盖 PDA/ProgramData 换址、upgrade/context 错位、owner/executable、payload 改字节、header 跳过、非零裁尾、伪造历史 Bank 标志、RPC body 与解析值不一致、native runtime pins、Token recipient 绑定、篡改保存净收款等。

## 固定 RPC 与正常 Parser→Router 差分契约

`r01_public_catalog_solana_process.py` 将同一 sourcebank 作为只读 loopback JSON-RPC：仅回答保存的 genesis、固定 slot 的原始 getBlock、已捕获地址的 getMultipleAccounts。重复读取返回相同账户 bytes、Clock.slot、Clock.unix_timestamp 和 blockhash；未知地址、其他 slot、写交易及其他 RPC 方法明确报错。捕获为 null 的 Oracle 与未捕获地址严格区分。账户补集必须以另一个 sourcebank 版本采集，不能并入旧固定 bank 冒充同高状态。

配置使用正常 `chain-parser-rust --config`（service.mode=rpc）及正常 `dex-router --config`，保留 project binary 的执行路径并保存其字节副本、运行前后 SHA-256。没有 fixture-parser、手填 Pool、内部 Math 替代进程或修改的 Go/Rust 生产实现。链 key 为 solana:mainnet-beta，source authority 仍是明确的离线固定样本。HTTP-development journal 是已有开发传输模式；此路径不构成 PG/Kafka 验收。

离线 freshness 使用已有测试配置允许的 315360000000 ms 上限，quote TTL=60000 ms；它只放宽测试配置，不刷新 Clock 或 blockTime。报价限定一个真实池、一个 hop、无 split，输入为1000000 WSOL 最小单位，caller/recipient 取原 SBF 交易中的不同账户。

```sh
python3 integration/tools/acceptance/r01_public_catalog_solana_process.py prepare \
  --output integration/artifacts/local/r01-solana-process-inputs
python3 integration/tools/acceptance/r01_public_catalog_solana_process.py run \
  --output integration/artifacts/local/r01-solana-process-normal-run \
  --timeout 45 \
  --parser-bin chain-parser-rust/target/debug/chain-parser-rust \
  --router-bin dex-router/target/debug/dex-router
```

每个输出目录保留 normal config、Parser/Router 日志、RPC 请求与响应 hash、typed baseline（若有）、真实 `/v1/quote` HTTP 响应和比较结果。只有 HTTP200、固定 bank/池 scope 绑定、consumedIn=1000000、refund=0 和逐最小单位相等才允许授予相应差分资格；运行中 binary 改变会撤销资格。`netBuyAmountEstimate=null` 保持 unknown，禁止用 gross 或 minBuyAmount 代替 quote net。

账户样本中原 SPL Token 的公开身份为：ProgramData `3gvYRKWyXRR9xKWe1ZjPhLY5ZJRN7KDB4rFZFGoJfFk2`，upgrade slot419472000，原 payload108600 bytes，SHA-256 `8190d3f7ceb6cb7a7a8d8924bff89f9f611e15ce1f806f2b6237f3311a98f697`，owner为 Upgradeable Loader。正常 parser 若只接受 immutable loader，必须保留 `TOKEN_PROGRAM_VERSION_UNSUPPORTED`，不得将账户改写为旧 loader 或拿36字节 Program 头 hash 冒充 ELF hash。`process/` 的原始观测展示该拒绝路径及 Router `503 CHAIN_NOT_READY`，没有将缺失报价写成0或数学差分通过。

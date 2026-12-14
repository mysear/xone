# XONE 兑换量与执行准备联调

静态前端直接调用 `dex-router`，页面不维护兑换公式。链、Token、可用方向、协议、Pool、View 和 graph version 来自当前可报价图；金额使用最小单位整数，支持 ExactIn 和 ExactOut。输入变化会撤销旧结果并防抖请求，解析版本变化、失联和报价到期会使旧结果失效。

交易报价展示执行步骤、池适配器版本和绑定摘要。页面按最终选中的路线核对重复用池顺序、协议视图、调用方、收款方和币种，重新计算路线、费用、执行绑定和报价编号。校验需要支持 Web Crypto 的本机或 HTTPS 环境。摘要一致仅表示响应字段互相匹配，不能证明来源可信或保证成交。免地址估算不包含执行绑定。

## 启动

先启动解析器和 Router，使 Router 获得可用 ReplicaView：

```bash
cd frontend
npm run dev
```

浏览器访问 `http://127.0.0.1:5173`。Router 默认地址为 `http://127.0.0.1:8080`，也可以通过 `?api=` 指定。计算兑换量时，前端省略 caller 和 recipient。准备交易时，在执行区填写实际调用方和收款方，再获取交易报价。页面以最小单位展示整数金额。

估算和交易报价若触及预算，详情按 `quality.budgetReasons` 顺序列出搜索截断原因。结果仅代表已评估范围内的选择，不能保证全局最优。若 Router 返回 `BUDGET_EXHAUSTED`，页面提示计算超时，不展示本次未完成的金额。

收到 HTTP 429（包括 `RATE_LIMITED` 和模拟、提交繁忙）时，页面按 `Retry-After` 整秒提示等待，缺失或无效时按 1 秒处理。等待期间暂停报价和自动轮询，仍可手动刷新链池和回执。倒计时结束不会重发失败请求，可手动重新计算或修改输入触发新的估算。交易始终需要手动发起。

估算或交易报价返回 HTTP 503 且错误为 `CHAIN_NOT_READY` 或 `STATE_TOO_OLD` 时，页面清空旧金额和执行资格。若 `stateWatermark` 完整且响应链与请求一致，页面显示本地最近发布的区块或槽位、时间、日志序号、纪元、代次和哈希。该快照可能已撤销，仅供诊断。可刷新链和池，等待新快照后重新获取报价。

最大落后量留空时按本地快照报价。填写 0 至 18446744073709551615 的整数后，估算和交易报价都会请求解析节点核对链头。0 要求快照与观测头一致。EVM 按区块计，Solana 按槽位计，包含跳过的槽位。核对失败时不自动改用本地模式。修改限制会清除旧报价及执行资格。

快照年龄为 Router 返回响应时的毫秒值。观测头不能证明最终性。交易报价显示 UTC 到期时间，核对链头时另列有效高度上限。免地址估算没有执行有效期。

已有报价时，点击 ⇄ 会用正向预计到账量作为反向卖出量，并选择 ExactIn。勾选自动计算时，页面随即请求反向估算。

`/v1/quote` 和 `/v1/quote-exact-out` 接受同时省略两项地址的 `FAST` 请求，返回 `estimateOnly: true` 和 `INDICATIVE`。估算采用快照中的协议状态。Slipstream 采用快照记录的参考费率，Managed Balancer 的 BPT 路线需要实际账户权限和余额。交易准备、构建和 `VERIFIED` 报价使用包含两项实际地址的请求。

执行准备区通过 `POST /v1/quotes` 获取交易报价，`mode` 为 `EXACT_IN` 或 `EXACT_OUT`。默认选择 `FAST`，结果标记为 `INDICATIVE`。选择 `VERIFIED` 后，页面要求 Router 返回成功的独立验证结果，并检查计划哈希、执行选择及证据字段。验证不可用时不会自动重试快速报价。切换验证方式会撤销旧交易报价和准备结果，保留免地址估算。

买入数量和卖出数量保留原始兑换金额。可折算网络费时，详情按最小单位列出费用后估算、计价币种、估值时间和排序依据。ExactIn 从买入量减去网络费，ExactOut 在实际消耗的卖出量上加网络费。费用后估算用于比较方案，不会再次从收款中扣除。完整净额缺少依据时，页面列出原因并保留可用的原币费用。免地址估算不包含交易费用。

共享池方案胜出且有可比的单路线时，页面显示同一快照、请求和费用口径下的本地仿真对照。固定输入比较扣费后的买入量，固定输出比较含费的卖出量。即使最终报价经过独立验证，对照范围也只包括本地评估过的单路线。缺少对照证据时页面不显示差额。

API Token 按 Router 地址保存在当前浏览器会话的 `sessionStorage` 中，关掉会话即失效；切换 Router 不会自动携带另一地址的凭据。前端不从源码中读取部署凭据。

### 七链固定区块联调

从仓库根目录展开已留存的区块和池证据，并启动回放。默认使用 `chain-parser-go/bin/chain-parser-go` 和 `dex-router/target/debug/dex-router`，启动进程在本机监听 24 小时。

```bash
evidence=integration/test/source/deployment-catalog/evidence
for archive in avalanche-lfj-v21-101598757 base-v3-aerodrome-v2-63180533 \
  ethereum-uniswap-26511767 ethereum-uniswap-normal-26511767 ethereum-dai-weth-26511767 \
  fixed-evm-2026-11-28 op-arbitrum-fixed-2026-11-28 evm-quote-playground-inputs; do
  tar -xkf "$evidence/$archive.tar.gz"
done
python3 integration/tools/acceptance/evm_quote_playground.py --port 18080
```

用 `?api=http%3A%2F%2F127.0.0.1%3A18080` 打开前端。选择 `evm:1`，以 USDC 最小单位 `100000000` 卖出给 DAI，最大跳数设为 2，计算兑换量可以查看经过 WETH 的两跳路线。池表显示各链快照的区块及时间。

点击 ⇄ 会把预计买入量填为反向卖出量，并使用 ExactIn。USDC 与 DAI 的两个方向都经 WETH，可用不填地址的 ExactIn 和 ExactOut，最大跳数至少为 2。

启动前端与联调 Router 后，在 `frontend` 运行 `node test/evm-quote-playground-browser.mjs` 可复验七条 EVM 链的已发布池列表、免地址双向单跳 ExactIn 和 ExactOut、报价所用的池路径和区块快照。Ethereum 样本还覆盖双向二跳 ExactIn 和 ExactOut、ExactIn 限制为一跳时的提示，以及从固定输出报价反向切换。浏览器依赖与其他 Playwright 回归相同。

### 八链预览

同一个 Router 可以同时读取七条 EVM 链的回放和 Solana 最新的 finalized HTTP 快照。展开上面的 EVM 证据，以及 Solana 复验说明中的两个归档，准备好同一说明中的锁定 Python 运行时后，从仓库根目录启动。 [Solana 复验说明](../integration/test/source/deployment-catalog/solana-rebuild/README.md)

```bash
source_dir=integration/test/source/deployment-catalog
python3.13 -B integration/tools/acceptance/evm_quote_playground.py --port 18087 \
  --solana-endpoint https://api.mainnet-beta.solana.com \
  --solana-catalog "$source_dir/recapture-2026-11-28.JK5g7GVQ/catalog.json" \
  --solana-bank-directory "$source_dir/solana-rebuild/recapture-2026-11-28"
```

前端 API 地址设为 `http://127.0.0.1:18087`，待 Solana 就绪后，可查看 Raydium CPMM、Raydium CLMM 和 Orca 共四个池。WSOL ↔ USDC 可直接报价，USDT ↔ USDC 经 WSOL 两跳。

### EVM 固定块池表

池表按所选链展示 Router 在该固定区块发布的池。联调实例共加载 12 个历史样本池。

| 链 | 池数 | 协议 |
| --- | ---: | --- |
| Base (`evm:8453`) | 3 | Uniswap V3、Aerodrome V2、Aerodrome Slipstream |
| Ethereum (`evm:1`) | 3 | Uniswap V2（2 池）、Uniswap V3 |
| OP Mainnet (`evm:10`) | 2 | Uniswap V3、Velodrome V2 |
| Arbitrum One (`evm:42161`) | 1 | Uniswap V3 |
| BNB Smart Chain (`evm:56`) | 1 | PancakeSwap V2 |
| Polygon PoS (`evm:137`) | 1 | Uniswap V3 |
| Avalanche (`evm:43114`) | 1 | LFJ Liquidity Book V2.1 |

## CORS

Router 的 `api.cors_allowed_origins` 可配置允许的前端 origin，例如：

```yaml
api:
  cors_allowed_origins:
    - http://127.0.0.1:5173
    - https://quotes.example.com
```

配置为空时只允许本地 `http://127.0.0.1:5173` 和 `http://localhost:5173`，不再向任意网站反射 origin。认证规则继续生效，不启用跨源 cookies。该字段是已有 api 配置的一部分，片段不能替代服务完整配置文件。

## 执行准备

### 单独准备卖币授权

DirectV2、Router02 和 Pancake V3 的交易准备只被 `EVM_APPROVAL_REQUIRED` 阻止时，页面显示「卖币授权不足」。如果同时缺少代币或支付网络费的原生币，先处理余额问题并重新取价。

Ethereum 和本地链 31337 的标准 Uniswap V3 可在构建兑换模板前复查授权。填写付款人、收款人和金额，选择 FAST 并勾选标准 V3 模板，点击「先获取 V3 授权报价（不构建兑换模板）」。这一步只获取报价，不请求兑换模拟。若已有有效模板，也可直接复查。模板中的额度来自本地模拟，页面以钱包节点最新区块的账户与存储证明为准。

在模板生成前，页面从报价路线和池配置核对路由合约、代币及最高输入。此时尚无完整的兑换费用预算，钱包仍需单独估算授权费用。额度足够时直接重新取价并构建兑换模板。完成授权复查不代表兑换模拟通过。

1. 在安全连接下点击「用钱包节点复查授权」。连接付款账户后，页面核对网络、合约、余额和授权，并只读模拟 ERC-20 `approve`。该操作会向钱包节点披露账户和授权调用。
2. 核对卖币合约、授权对象和额度（代币最小单位）。如果已有非零额度，本次只能将其归零。额度为零时，DirectV2 使用报价的实际扣款，Router02、标准 V3 和 Pancake V3 使用输入上限。页面不提供无限授权。
3. 勾选确认后点击「复查并下载授权调用」。页面再次复查，允许最新区块向前推进。区块回退、同高度哈希改变、报价锚点或授权条款变化均取消下载。JSON 记录最后复查的区块。`transaction` 是独立未签名调用，`to` 是卖币合约，`data` 指定授权对象和额度，原生币转账额为零。页面不请求签名或发送交易。
4. 如需执行，请在外部钱包重新核对网络、合约、授权对象、额度、nonce 和费用。授权交易单独收费。归零确认后重新取价，才能准备限额授权。限额授权确认后再次取价、检查执行账户和兑换条款。

Ethereum 和本地链 31337 的 Router02 授权复查要求钱包节点支持按区块哈希读取 `eth_getProof`。页面在报价块和最新块分别核对区块头、付款人账户、卖币余额、授权额度，以及路由、工厂、沿途池和代币合约的代码。两个高度相同时只核对一次。节点无法提供对应证明、工厂地址不一致或复查时区块被替换，均会阻止下载。

**报价过期不会撤销已上链的授权。** 授权对象可在额度内转走代币。下载后页面清除当前交易报价，请勿复用旧文件。若授权对象变更或不再兑换，请在钱包中检查和管理剩余额度。

本地链 31337 的[标准 V3 回放](../integration/README.md#本地链-31337-标准-v3-回放)使用固定地址和运行码的 ApprovedToken，余额和授权映射分别位于槽 0 和槽 1。该代币在最大授权下也会扣减额度。Router02 回放使用另一种代币，映射位于槽 1 和槽 2，最大授权保持不变。

#### 外部钱包授权后核账

1. 将浏览器钱包切换到授权时的网络，展开「卖币授权交易核账」。选择本页下载的原始未签名授权调用 JSON（最多 64 KiB），填写外部钱包返回的授权交易哈希。报价过期或刷新后仍可查询。归零与限额授权是两笔交易，分别使用各自的文件和哈希。
2. 核对文件中的付款人、卖币合约、授权对象与额度。勾选同意后点击「只读核账」。文件在浏览器本地读取，钱包节点会收到交易哈希、相关地址和额度查询。页面不请求连接账户、签名或广播。
3. 收录后查看执行结果、执行费、收录块末和最新观测区块的额度。执行费按 Gas 用量和有效单价计算。Base 和 Optimism 还会显示 L1 数据费、运营商费用及三项合计。回滚也可能付费。即使交易成功，其他调用也可能已消耗或修改额度，请重新取价并复查。若节点未见交易或仍待打包，请稍后重查，勿重复提交。

保持面板打开，使用相同文件和哈希再次勾选查询，可复查上次收录是否变化。若页面先前核验过待打包交易的签名，复查时原交易消失，页面会根据付款账户证明核对交易序号（nonce）。首次查询就未见交易时，无法从未签名文件得知钱包选用的序号。

序号已消耗时，从观测区块向前检查最多 16 个候选区块及其父块，止于授权复查块。只有在区块交易根和回执根核验通过、签名人和序号均与原交易一致且哈希不同时，才显示替换交易的哈希及收录区块。双节点模式要求两端结果一致。仅发现序号已消耗时不能确定是哪笔交易，找到替换交易也不能据此认定原授权生效。

若替换交易的目标合约、原生币转账额和完整调用数据都与授权文件一致，页面会在本次只读查询中继续核对替换交易的收录、执行结果、费用和实际额度。原交易仍显示 `UNSEEN`。此时成功、回滚和可选的 `finalized` 覆盖结果均指替换交易。若替换调用不同，例如钱包改了授权额度，页面只列出替换交易供另行核对。页面不会自动重发。

关闭面板、清除、更换文件、修改哈希或刷新会丢弃对照记录。文件中的历史报价和准备摘要仅供对照，核账不会恢复旧报价的有效性。

默认只查询钱包节点。勾选「用第二个节点复核授权交易」后，填写独立于钱包服务且允许跨域读取的公共 HTTPS RPC 地址。请勿填写密钥、凭据、查询参数或片段。每次核账前需单独同意向两个节点发送查询。修改节点设置会取消正在进行的查询并清除本次同意。核验失败时页面停止双节点核账，不采用单方结果。

双节点分别核对交易和回执，按共同的较低链头复核额度。链头跨度最多 16 块。对近期已收录交易，可另勾选检查 `finalized` 标签。收录区块与检查点的核对跨度最多 32 块。页面显示共同的较低检查点，`COVERED` 表示两个节点都报告已覆盖收录块，`NOT_COVERED` 表示尚未共同覆盖。历史交易可关闭覆盖检查后重新核账。两个节点可能共用上游，标签覆盖不能证明主网最终性或独立故障域。

Ethereum、BSC 及本地测试链 31337 支持受 EIP-155 保护的传统交易和类型 1、2 交易。Base 的 Jovian 和 Optimism 的 Jovian、Karst 规则下仅支持类型 2 授权交易，升级块除外。页面核对收录块首笔 L1 属性交易、签名交易字节及回执费率，缺少所需证据时核账停止。节点需支持完整区块、历史回执和按区块哈希读取合约状态。

核账节点还需支持按区块哈希调用 `eth_getProof`。页面分别对照收录块和最新观测块的状态根，核验卖币合约的代码哈希，以及付款人给指定授权对象的额度存储槽。双节点复核使用两端共同观测的高度。Ethereum、Base 和 Optimism 的 USDC 还会核对代理指向及实现合约的代码哈希。未识别的代币版本、缺少证明或证明与 `allowance` 查询不一致时，页面停止核账。

#### 本地复验授权调用

从仓库根目录运行。先将 `XONE_GRID_REPORTS` 指向已有的[三链 V2 归档报告目录](../integration/README.md#三链-v2-单池执行回放)。需要本机 Chrome、Playwright 和 `integration/.runtime/stable-reference` 中的 ethers 与 Ganache。可用 `PLAYWRIGHT_MODULE` 指定 Playwright 模块目录。

```sh
(
  set -e
  : "${XONE_GRID_REPORTS:?请先设置固定网格报告目录}"
  work=$(mktemp -d)
  trap 'rm -rf -- "$work"' EXIT
  export XONE_DIRECT_V2_FIXTURE_DIR="$work/direct" XONE_PANCAKE_PREP_DIR="$work/pancake"
  export XONE_API_EVM_PREPARATION_DIR="$work/router" XONE_BROWSER_OUTPUT="$work/browser"
  mkdir "$work/direct" "$work/pancake" "$work/router" "$work/browser"
  export XONE_DIRECT_V2_TEST_CALLER=0x7e1798b1c51220c458bd32fe70dec467716d74fb
  export XONE_BASE_PRESTATE="$PWD/integration/test/source/deployment-catalog/evm-continuation-v2/anchor-iteration-ee66n2qk/base/prestate-evidence-v2.json"
  export RUST_MIN_STACK=16777216
  (
    cd dex-router
    cargo test --offline --locked -p xone-quote-api --lib direct_v2_preparation
    cargo test --offline --locked -p xone-quote-api --lib pancake_router_binds_both_single_directions
    cargo test --offline --locked -p xone-quote-api --test evm_preparation
  )
  node --test frontend/test/evm-approval.test.js
  node frontend/test/evm-approval-browser.mjs
  node frontend/test/evm-approval-vm.mjs
  XONE_APPROVAL_RECEIPT_INPUT="$XONE_BROWSER_OUTPUT/approvals.json" node --test frontend/test/evm-approval-receipt.test.js
  node --test frontend/test/approval-op-fees.test.js
  node frontend/test/evm-approval-receipt-browser.mjs
)
```

浏览器脚本将 DirectV2 的下载结果写入 `$XONE_BROWSER_OUTPUT/approvals.json`。VM 脚本在本地 Shanghai 环境执行 12 组归零和限额授权调用，使用 BSC、Base 和 Optimism 归档代币运行码，Optimism 使用测试地址映射。账户、授权对象、资金和初始额度均受控。此项只验证调用与合约运行码的兼容性，未验证主网部署，实际操作仍须在归零确认后重新取价。

授权核账用例对 Optimism 的测试地址映射执行拒绝检查，另用该网络登记的代币地址构造隔离账本，验证归零、限额授权和费用。Pancake V3 下载测试使用模拟代币地址，核账正例单独使用 BSC 登记的 WBNB。测试未向公网提交交易。

复验 Ethereum 标准 V3 时，先运行[六链标准 V3 交接](../integration/README.md#六链标准-v3-报价与签名结算交接)，再在同一终端运行 `node frontend/test/v3-approval-browser.mjs`。浏览器读取本轮隔离账本生成的报价、模板和钱包响应。另有[从零授权到兑换结算的回放](../integration/README.md#ethereum-从零授权到兑换结算)，使用会发出 Approval 事件的测试代币，分别核对授权和兑换的链上记录。

### DirectV2 单池预检与下载

管理员可在已配置的 BSC Pancake V2、Base Aerodrome V2 和 Optimism Velodrome V2 波动池上准备交易。先确认 [Router 的执行器和代币配置](../dex-router/crates/execution-preparation/README.md#prepare-a-directv2swap-transaction)，再填写付款人、收款人、兑换量和费用上限。页面使用当前报价请求 `POST /v1/quotes/{id}/prepare-direct-v2`。

同一池同时支持原路由器与 DirectV2 时，默认使用原路由器。勾选「使用 DirectV2 单池执行器」后重新准备交易。仅支持 DirectV2 的池无需勾选。变更费用、账户或执行器后，需重新准备。

ExactOut 的实际支出决定所需余额和授权。未用预算留在付款人账户。Base 和 Optimism 的费用预留包含执行费上限、L1 数据费上限和运营商费用，L1 估算值不再重复计入。页面复算预留总额，预言机读数来自节点。下载前核对收款人、执行器、授权对象和金额。下载待签名 JSON 无需连接钱包。固定块预检不能证明交易最终成交。

#### 可选的钱包复查与仅签名

1. 准备通过后，点击「用钱包节点复查 DirectV2」。钱包节点会收到付款人、收款人和交易调用数据。页面核对链与区块、合约运行码、资金、授权和费用，并调用 `eth_call`。这一步无需签名。
2. 核对交易条款后，勾选确认框，点击「钱包仅签名并下载」。钱包必须支持 `eth_signTransaction`，付款账户必须匹配。页面会在签名前后复查状态，在本地核对签名字节和签名人。钱包拒绝或不支持时流程停止，不会改用发送交易的接口。
3. 下载的已签名原文可被持有人广播。请妥善保管，不要贴入聊天、日志或问题报告。取消页面操作不能撤回钱包已经生成的签名。仅签名流程不会上传签名或广播交易。

DirectV2 钱包复查及签名前后检查要求两种代币的存储布局和按规范块哈希读取的 `eth_getProof`。缺少布局时，准备通过后仍可下载待签名交易。页面为报价块和最新块分别重算区块头哈希，核对运行码，再用同一状态根核验付款账户的 nonce、原生币余额、卖币余额和给执行器的授权。证明必须与节点查询结果一致。Base 和 Optimism 的归档 USDC 还核验代理指针、实现账户及实际实现代码，卖方余额的黑名单标志必须为零。任一证明缺失、实现发生变化或签名前后的同一区块头不一致时，页面不会交付签名。该校验依赖钱包节点提供的规范链视图，不独立证明最终性。

#### 可选的钱包节点广播

仓库默认关闭 DirectV2 广播。仅在获得部署授权并完成准入复核后，管理员才能在 [direct-v2-policy.js](src/direct-v2-policy.js) 的 `approved` 数组中配置获准部署。每项同时指定 `chainKey`（如 `evm:8453`）、`target`（执行器小写地址）和 `codeSha256`（运行码 SHA-256，小写 64 位十六进制）。三个字段都必须与当前准备和池配置一致。Router 配置、URL 参数和浏览器存储均不能打开此选项。

获准部署完成钱包复查后，可在单独的广播确认框核对条款并点击「签名并广播真实交易」。切换操作会取消另一项确认。签名前后仍检查状态与账户。页面使用 Web Locks 和本地存储，在向钱包节点调用一次 `eth_sendRawTransaction` 前，按链、付款人和 nonce 保存核账包、交易哈希、摘要及提交状态。浏览器不支持锁或无法保存记录时停止。签名原文不写入存储，也不交给 Router。

节点返回与本地相同的交易哈希时显示 `SUBMITTED`。超时、响应丢失或哈希不符等情况显示 `UNKNOWN`。两种状态都需要核账。取消、关闭或刷新页面无法撤销已发出的交易，失败仍可能消耗网络费。页面不会自动重发，同源同一浏览器保留记录时也会拦截使用相同付款人及 nonce 的重复广播。此保护不跨设备或浏览器配置，清除网站数据会移除保护。请勿同时使用其他渠道提交。

请另存交易哈希、摘要并下载核账包。刷新后展开「DirectV2 外部交易核账」，选择本机提交记录以载入文件、摘要和交易哈希。浏览器保存的记录包含公开交易和账户信息，不能作为独立可信来源。对照另存的值，确认网络和见证选项后点击「只读核账」。

#### 外部交易核账

签名后点击「下载 DirectV2 核账包」，另存页面显示的 SHA-256 摘要和交易哈希。核账包不含签名字节。刷新页面或报价过期后，在「DirectV2 外部交易核账」中选择原 JSON 文件，填入另存的摘要与交易哈希，切换钱包到对应网络并点击「只读核账」。

钱包节点需要提供交易、回执和历史状态。尚未收录时请稍后重查。成交时分别核对实际支出、剩余预算与收款，回滚时仍需核对费用。默认只查询钱包节点。

DirectV2 没有回执时，页面复算观察到的链头哈希，用付款账户的状态证明核对 nonce。如果 nonce 已被消耗，从首次观察的链头沿父块最多回查 16 个候选区块，止于报价块。找到 nonce 变化的区块后，通过完整交易根和收据根校验区块，按该交易的签名格式重建签名消息并恢复付款人。仅当签名匹配、nonce 相同且交易哈希不同，才显示另一笔交易的哈希、区块高度和区块哈希。双节点观察须一致。

nonce 变化也可能由其他操作引起。超出回查范围或未识别出同 nonce 交易时，页面仅提示 nonce 已消耗。另一笔交易的收录不能证明原交易成交，也不能证明最终性。请核对钱包记录，避免重复提交。

在 BSC、Base 和 Optimism 上，如果另一笔 Type 2 交易只调整了每 Gas 费用上限或优先费上限，页面会按新哈希单独核账。链、签名人、nonce、目标、转账金额、调用数据和 Gas 上限须保持一致，访问列表须为空。原交易仍显示 `PENDING`。替换交易的收付和费用单独列出，不能据此确认最终性。

Base 和 Optimism 的 DirectV2 核账以收录块哈希调用 `eth_getTransactionByBlockHashAndIndex`，读取第 0 笔 L1 属性交易。浏览器核对该笔交易在区块中的位置、成功回执、存款来源哈希和重编码后的交易哈希，再把解码出的 L1 与 Blob 价格、费率系数和运营费参数与兑换回执逐项比对。页面显示属性交易哈希和来源哈希。双节点模式对两份观察分别验证。缺失首笔交易、来源不符或两份观察冲突时，核账不能通过。

浏览器在本地重建已签名的 Type 2 交易，按完整字节复算 FastLZ 压缩长度、Fjord 数据费和 L1 用气量，按执行区块对应的规则复算运营费。兑换回滚时也要核对费用。BSC 仅核对执行费。

三条链的已收录交易均需节点支持 `eth_getBlockByHash` 返回全块交易以及按区块或逐笔查询回执。浏览器在独立 Worker 内按区块顺序重编码交易与回执，重建两棵树并核对执行区块头哈希。页面显示交易根和收据根。该核对覆盖目标签名字节、日志顺序、累计用气量和 OP 存款扩展字段。

DirectV2 成交和回滚均要求每个节点支持按规范区块哈希调用 `eth_getProof`。浏览器复算父块头哈希，核对收录块的父块引用，再按这两个区块各自的状态根验证付款人账户证明，核对原生余额、nonce 和空代码哈希。节点缺少历史证明、忽略区块哈希或复查时区块头不一致，核账均不通过。

两种代币的账户证明需绑定已核对 SHA-256 的运行码。浏览器按核账包中 `directV2Router.tokenStorageLayouts` 的布局计算存储键，验证付款人的卖币余额、收款人的买币余额、执行器与池的两种代币余额、付款人给执行器的卖币授权，以及 Base 和 Optimism 的池外手续费接收方卖币余额。每项都在父块和收录块核对存储证明与合约查询结果。

普通代币需经配置确认，使用 Solidity 地址映射直接存放余额和嵌套地址映射存放授权。[三链固定版本](src/model.js)按链、地址和运行码摘要识别。Base 固定 WETH 和 USDC 的版本。Optimism、BSC 的其他配置版本沿用原有配置规则。归档 WETH、WBNB 使用槽 3、4，在最大授权下保留额度。USDC 使用槽 9、10，BSC USDT 使用槽 1、2，两者在最大授权下仍扣减实际支出。归档 BSC USDT 在卖币 `Transfer` 后发出 `Approval`，其余归档版本只发出 `Transfer`。

涉及归档 Base 或 Optimism USDC 时，每个节点在父块和收录块都要证明代理的实现地址槽指向对应链的固定实现，并在同一状态根下核对实现账户的代码哈希。浏览器验证完整存储字后，仅对 USDC 余额移除最高位的黑名单标志，授权仍按 256 位核对。余额核验不能证明持有人可转账。页面在验证收据根后扫描整个收录块。只要该代理发出过 `Upgraded(address)` 事件，即使块尾已恢复原实现，也会拒绝核账。未发出此事件的块内变化仍需通过执行回放核实。

布局和运行码摘要随原始核账包保存，依赖配置方确认其对应关系。旧包缺少布局时仍可查询待收录状态，已收录交易无法通过核账。证明仅绑定所观察的区块头，浏览器未独立验证共识或主网最终性。

支持传统交易、类型 1、2、4，以及 BSC 类型 3 和 OP 系列的 `0x7e` 存款。每块最多 4096 笔交易和 16384 条日志，重编码交易每笔最多 128 KiB，整块合计最多 4 MiB。Worker 无法加载、字段不完整、超限、超时或链头复查不一致时，页面停止核账。双节点模式分别执行整块核对，按原有上限限制响应总量。

部分节点会在运营费为零时同时省略运营费系数和常数。此时页面按收录区块哈希查询已核对代码的费用合约，传入实际用气量，只有返回零才继续。仅缺一项、复算结果不符、费用超出适用上限或与付款人原生币净扣款不符，均无法通过核账。

原交易沿用准备时的网络费上限。只调费的替换交易按新签名中的每 Gas 费用上限计算执行费预算。Base 和 Optimism 按新签名字节重算数据费，仍分别检查原有的数据费和运营费上限。实际总费用超过原网络费上限时，页面提示超支。

可勾选「再向第二个节点核账并检查 finalized 标签」，填写与钱包来源独立、支持跨域和历史查询的公共 HTTPS RPC 地址。请勿在地址中填写密钥。两个节点都会收到交易哈希、相关地址和历史状态查询。任一查询失败或数据有冲突时，页面会停止双节点核账。

已收录时，默认以两个节点首次返回的较低 finalized 高度为共同检查点。DirectV2 对每个节点从收录块至该节点首次 finalized 区块复算区块头并核对连续父块链接。Base 允许同一秒内连续出块，拒绝时间倒退，不依赖节点可选的 `timestampMs`。Optimism 按秒、BSC 按区块头中的毫秒时间严格递增。两端都达到收录高度但任一端相距超过 128 块时，仅显示高度信息，不认定已覆盖。复查时可以一并填入上次记录的收录高度和区块哈希，检查同一高度的区块是否变化。页面无法证明原交易曾在旧块中收录，也无法确认节点是否由不同运营方维护或独立证明链上最终性。

DirectV2 还可填写本链外部可信检查点的十进制高度和区块哈希。请先从独立可信来源确认该区块已终结。两个节点首次报告的 finalized 高度均须达到检查点，页面核对从收录块至所填检查点的连续链接，最多 128 块。检查点本身的终局性依赖所选来源。缺少回执、检查点不符或超限时停止核账，不自动改用默认检查点。检查点哈希仅用于本地比对，不随表单上传或持久化。两个节点会收到按高度读取区块的请求。修改检查点会取消当前查询并清空旧结果。

从仓库根目录复验前端与 Rust 接口的一致性。需要本机 Chrome 和 Playwright；如果 Playwright 未安装在默认模块路径，请设置 `PLAYWRIGHT_MODULE` 指向模块目录。

```sh
export XONE_DIRECT_V2_FIXTURE_DIR="$(mktemp -d "$PWD/integration/artifacts/local/direct-v2-ui.XXXXXX")"
export XONE_DIRECT_V2_TEST_CALLER=0x7e1798b1c51220c458bd32fe70dec467716d74fb
export XONE_BASE_PRESTATE="$PWD/integration/test/source/deployment-catalog/evm-continuation-v2/anchor-iteration-ee66n2qk/base/prestate-evidence-v2.json"
(cd dex-router && RUST_MIN_STACK=16777216 cargo test --locked -p xone-quote-api --lib direct_v2_preparation) &&
node --test frontend/test/direct-v2-*.test.js &&
node frontend/test/direct-v2-preparation-browser.mjs &&
XONE_BROWSER_OUTPUT="$(mktemp -d "$PWD/integration/artifacts/local/direct-v2-wallet.XXXXXX")" \
  node frontend/test/direct-v2-wallet-browser.mjs
```

这里的地址仅供本地模拟钱包测试，请勿转入资产。测试需要仓库已有的合约归档、系统 `tar` 和本地 EVM 测试环境的 ethers。每次重新导出请使用新目录。签名测试不会连接用户钱包。

Base 的四组钱包样本使用区块 63,180,533 归档的 WETH 和 USDC 运行码及模拟账本。另可从仓库根目录执行 `node integration/tools/acceptance/direct_v2_base_proxy.mjs`，在本地内存链中加载归档合约，核对余额、授权和代理实现证明，并验证代理升级后核账会被拒绝。将 `XONE_GRID_REPORTS` 指向固定网格回放报告目录可同时复验 Base 和 Optimism，未指定时仅复验 Base。脚本无需签名或外部 RPC。

在仓库根目录执行 `node integration/tools/acceptance/direct_v2_op_attributes.mjs`，离线复验 Base 高度 65027083 和 Optimism 高度 160298309 的双节点归档。脚本用本地 `stable-reference` 的 ethers 重建区块内 Type 2 交易，核对签名、属性交易、回执和费用。历史交易费用与钱包共用 Fjord 算法和收据校验。归档入口接受最长 128 KiB 的其他路由器交易，且要求属性交易证明运营费的两个参数均为零。DirectV2 钱包保留 512 字节上限和执行块预言机核验要求。历史交易不能证明 DirectV2 钱包已在主网结算。

`XONE_BROWSER_OUTPUT` 为可选的报告目录。`direct-v2-handoff.json` 按链、方向和 ExactIn/ExactOut 记录 12 笔测试签名的报价标识、计划与准备摘要、交易哈希及收支。每笔分别模拟成功与回滚，两个结果代表同一交易在两种账本状态下的表现。双节点均为本地模拟，未广播交易。

### Meteora 交易准备

当前 `/v1/quotes/{quoteId}/prepare` 支持已验证的 Meteora 单池 ExactIn/ExactOut 模板。Router 对自身配置的链 RPC 发出只读请求，检查：

- genesis、finalized 账户批次、minContextSlot、Clock、program/code 版本；
- Pool、Oracle、BinArray、bitmap/Token2022 依赖与报价快照一致；
- 用户源/目标 Token 账户的 owner/mint/冻结状态及 WSOL backing；
- 输入余额、fee payer 和 `getFeeForMessage` 的费用余额。

输入账户不填时按 caller/recipient、mint 和 Token program 派生 ATA；也可填写已存在的账户地址。缺失源账户仍返回 blockers；缺失标准 SPL 收款 ATA 可勾选“加入创建指令”，同一笔待签名交易会先创建再 swap。该选项只允许 recipient/mint/Token program 派生的规范 ATA，核对固定 Associated Token Program 代码并计入租金；Token2022 收款账户创建和 SOL 包装仍未开放。账户满足条件后生成 legacy message 和带零签名槽的 transaction，前端可以下载完整 JSON，其中包含 planHash、snapshot、requiredSigners、blockhash 和有效块高。这个文件尚未签名、尚未广播，仍须生产独立验证和有效性复核。

勾选“只读模拟并核对实际到账”后，Router 调用自身配置 RPC 的 `simulateTransaction`，使用完整 unsigned transaction 和原 blockhash，不替换 blockhash；模拟后源/目标 Token 账户的实际收付必须与同一报价一致。成功标记为 `RPC_SIMULATED`，不等于生产 VERIFIED；失败或金额不一致不返回可下载的 unsigned transaction。创建租金与网络费分开展示，余额必须覆盖两项之和。

公开 `/build` 与 VERIFIED 的准入不因新增 `/prepare` 改变。准备结果只证明指定检查时刻的账户/消息满足本地模板条件，不证明交易会在将来的链状态中成交。

### Solana 优先费和待签名消息

在接受待签名消息前，页面从报价快照核对 `finalizedBlocks.quote`，再按槽位升序检查每个父槽和区块哈希，直到与账户读取槽一致的 `finalizedBlocks.accounts`。允许跳槽。跨多个父链接时，`VERIFIED_ANCESTRY` 的 `intermediates` 必须列全中间区块。若超过 32 条父链接，Router 会返回 `PREPARATION_ANCESTRY_LIMIT`，页面会清除该笔交易报价并提示重新获取。此检查只验证节点给出的区块关系，不证明历史 Bank 或共识最终性。

启用[优先费策略](../dex-router/README.md#solana-多跳与拆单的费用复核)时，页面把优先费列为消息网络费的一部分。下载、独立模拟和签名前，页面按报价策略重算优先费，重建单签名消息并核对指令、费用及未签名字节。以下命令使用本地 SBF 环境生成两跳、拆单和单池各两种报价模式的未签名样本，并在前端复验。在仓库根目录运行。

```sh
export XONE_PRIORITY_GRID_DIR="$(mktemp -d)"
(cd dex-router && RUST_MIN_STACK=16777216 cargo test --locked -p xone-quote-api \
  --test solana_native_economics -- solana_route_economics --test-threads=1) &&
  node --test frontend/test/solana-budget.test.js
unset XONE_PRIORITY_GRID_DIR
```

### 固定块 EVM 待签名交易复验

V2 ExactOut 的 `requiredInput` 是报价预计扣款，`inputLimit` 是可扣上限。准备交易时，余额和 `callerApproval.requiredInput` 均需覆盖上限。页面在下载和模拟前重新核对报价、路由、固定块账户与池状态、费用、ABI 和 EIP-1559 待签名字节。被阻断的准备结果不得含待签名交易。

仓库内置五份受控样本，可直接运行 `node --test frontend/test/evm-preparation.test.js`。要使用当前 Rust 实现重新生成样本，在仓库根目录执行以下命令。V2 使用本地回环 RPC，Pancake V3 使用受控路由和池参数。命令无需私钥，不广播交易。

```sh
export XONE_API_EVM_PREPARATION_DIR="$(mktemp -d)"
(cd dex-router && RUST_MIN_STACK=16777216 cargo test --locked -p xone-quote-api --lib --test evm_preparation) &&
  node --test frontend/test/evm-preparation.test.js
unset XONE_API_EVM_PREPARATION_DIR
```

#### Router02 钱包节点复核

在安全连接下打开页面，准备好 Router02 待签名交易后，点击「用钱包节点只读复核 Router02 交易」。页面会把付款人、收款人及完整交易数据发送给浏览器钱包的节点，不请求连接账户、签名或广播。请先确认信任该节点。

页面将钱包节点的链、创世区块及报价区块与交易准备记录比对。在最新区块按哈希复查合约代码、付款人的 nonce、余额、授权和费用条件，并用待签名交易执行 `eth_call`。ExactIn 核对首尾金额，ExactOut 逐跳核对金额并要求余额和授权覆盖最高输入。节点须支持按区块哈希读取规范状态。

页面显示的输入和输出来自指定区块上合约模拟返回的金额，单位为代币最小单位。该步骤没有核对交易后的余额变化，不能证明已成交、已扣费或最终到账。交易过期后请重新取价。

#### Ethereum 钱包资金证明

Ethereum 与本地链 31337 的 Router02 和标准 V3 在只读复核、钱包签名前、签名返回后以及提交前检查最新区块。钱包节点须支持按区块哈希查询 `eth_getProof`。页面重算区块头哈希，对照状态根验证付款人的原生币余额、nonce 和空代码，检查路由、工厂、池及代币运行码，并核对付款人的卖币余额和给路由合约的授权存储证明。ExactOut 需要覆盖最高输入。

任一端代币缺少已支持的布局、证明缺失、区块回读不一致或授权不足时，当前操作停止。若钱包已生成签名，页面无法撤销这次签名。交易模拟的返回金额与最终到账仍需分别验证。区块头及证明来自钱包节点，单个节点无法独立证明共识最终性。

#### Router02 独立本地模拟

Router 配置了匹配的本地执行状态时，准备完成后点击「独立本地模拟」。页面会重算执行承诺，核对待签名交易、交易返回金额、付款人与收款人的余额变化、授权额度和执行费。ExactOut 按输入上限检查授权，未用预算留在付款账户。模拟使用本地上海规则，费用只涵盖本地 EVM 执行，不能据此判断链上最终扣款。

模拟未通过时，页面区分交易回滚、执行中止和执行结果偏离计划。只有回执与本次准备、余额及费用相符时，页面才显示本地模拟的收付与费用。回滚和中止时应无代币收付，仍会消耗模拟 Gas。ExactIn 模拟若出现额外扣款，页面会列出超出输入上限的数量，单位为输入代币的最小单位。ExactOut 的未用预算无需退款。若证据不一致，请重新检查交易准备和本地执行状态。模拟不会广播交易或产生链上扣款。

在仓库根目录运行以下命令可用本地 Router、执行进程和 Chrome 验证两种报价模式、低 Gas 回滚与正常重试。需要 Playwright 和 Chrome。若 Playwright 安装在项目外，请将 `PLAYWRIGHT_MODULE` 指向其模块目录。

```sh
export CARGO_TARGET_DIR="$PWD/dex-router/target"
(cd dex-router && cargo build --locked -p xone-quote-api --example evm_dynamic_fee_harness)
node frontend/test/evm-prepared-browser.mjs
```

二跳和三跳复验使用 `dex-router/test/contracts/v2-path-execution.json` 中原版 Router02 的本地成交记录。完成上面的构建后，在仓库根目录运行以下命令。每个方向和报价模式使用独立的输出目录。若校验时报上游文件缺失（包括发布包中的 `.DS_Store`），按[原始合约包说明](../integration/tools/reference/evm-execution/README.md)运行 `evm-execution-fetch.py` 恢复完整依赖后再验。

```sh
(
set -e
python3 -B integration/tools/acceptance/v2_path_reference_check.py
out=$(mktemp -d "$PWD/integration/artifacts/local/router02-path.XXXXXX")
for mode in EXACT_IN EXACT_OUT; do
  for hops in 2 3; do
    for reverse in false true; do
      id="$mode-$hops-$reverse"
      XONE_EVM_PATH_CASE="$id" XONE_EVM_PREPARED_BROWSER_OUTPUT="$out/$id" \
        node frontend/test/evm-prepared-browser.mjs
    done
  done
done
)
```

路径样本保留了账户、存储、池储备和成交金额。原件缺少交易前的完整区块头，回环 RPC 在测试中补齐头字段，使用执行区块的基础费。钱包预检需要本地 Ganache。测试从这些账户重建账本，使用该账本的状态根和证明，把最新块映射到报价后的下一高度，重新计算区块头哈希。浏览器据此复核资金和路径合约，不能证明公网节点状态。

#### Router02 授权下载与账本复核

沿用上面的构建、Chrome 和本地 Ganache 环境。以下命令从本地样本重建账户和存储。Rust 测试服务按付款人和路由地址复算授权槽，使用隔离账本的区块头生成报价与交易准备。页面通过只读钱包分别验证报价块和最新块。测试先破坏一份合约证明，检查下载被阻止，再从新页面下载完整授权调用并交给隔离账本执行。

```sh
node frontend/test/router02-approval-browser.mjs
node frontend/test/router02-approval-browser.mjs \
  EXACT_IN-1-false EXACT_IN-1-true EXACT_OUT-1-false EXACT_OUT-1-true
```

第一条命令覆盖两跳和三跳，第二条补充单跳。每个方向和报价模式分别从零额度和已有 1 个最小单位额度开始。已有额度时先归零，收录后重新取价，再授权输入上限。限额授权收录后，再次读取付款人余额、交易序号与授权，重启本地报价服务，重新生成兑换计划。

页面对新计划执行独立模拟并复查钱包状态。测试程序在同一隔离账本签名，经本地 Router 核签后兑换，按回执核对实耗、实收、费用和剩余额度。ExactOut 使用页面默认的 50 个基点滑点，最高输入按最小单位向上取整。该回放无法证明公网最终性或故障域独立性。

上述回放还会在授权后的独立快照上执行调费替换交易，分别检查成交和过期回滚。回滚时先确认拒绝 Ganache 的非规范回执根，再使用规范编码重建的测试块验证核账。运行 `node frontend/test/router02-replacement-call.mjs` 可独立检查仅调整费用上限、仅调整优先费，以及同时改变 Gas 上限或访问列表的四种情况。

#### Router02 可选广播

默认仅签名和核验。管理员在获得部署授权并完成准入复核后，可在 [router02-policy.js](src/router02-policy.js) 的 `approved` 数组中指定 `chainKey`、`target`（小写执行器地址）与 `codeSha256`（小写 64 位运行码摘要）。默认名单为空。报价路径中每一跳都要与该部署一致。页面仅在独立模拟、钱包签名和 Router 核验通过后为已批准的部署显示广播选项。

核对金额、网络费预算和签名交易哈希，先下载核账包，另存摘要。如选择「广播已核签的真实交易」，请单独勾选广播授权。页面再次核对钱包状态和交易后向钱包节点提交已核验的签名原文，无需重新签名。停止等待不能撤销可能已发出的交易。请勿同时让其他系统广播。

Router02 与 DirectV2 在同一浏览器同源下共用链、付款人、nonce 锁和提交记录。发送前在本机保存核账包、摘要和交易哈希，不保存签名原文。浏览器无法锁定或保存时不会发送。清除网站数据、使用其他设备或其他来源均无法依靠本地记录防重。钱包节点返回匹配哈希后显示 `SUBMITTED`，丢响应或返回其他哈希时显示 `UNKNOWN`，均不自动重发。展开「Router02 外部交易核账」后选择本机记录，核对独立留存的哈希和摘要，再点击「只读核账」。本机记录不能证明交易已成交。

#### Router02 签名后如何留存和核账

页面会用交易签名恢复付款地址。钱包返回的签名与报价付款人不符时，页面会停止核验，签名原文不会发给 Router。核账时，页面也会对节点查到的待打包交易和已收录交易重新核对签名人。

1. 钱包仅签名并通过 Router 核验后，先下载 Router02 核账包。另行保存页面显示的 SHA-256 摘要和签名交易哈希。文件包含交易模板、报价和账户信息，请妥善保管。核账包不含签名原文，不能用于提交交易。
2. 如需把交易交给外部执行系统，再下载一次性签名原文。取走原文后，页面会清除本次签名和核账包下载状态。核签成功并不能证明已广播。
3. 刷新页面或报价过期后，仍可将钱包切换到原网络，选择原始核账包并填写先前独立保存的摘要和交易哈希。请勿重新格式化 JSON。核账使用包内的链信息，无需重新报价。
4. 只读核账会向钱包节点查询交易、回执和历史余额。请使用可信且支持按区块哈希读取历史状态的节点。成功时核对实付、实收、未用额度和费用。回滚时仍可能扣除 Gas。未用额度与退款是不同的金额。

单节点核账反映查询时的链上状态，无法独立证明最终性。暂无回执时，页面会区分查到匹配的待打包交易、未查到交易但付款人的链上 nonce 已前移、未查到交易且 nonce 未前移。三种情况都无法确认成交。请先向外部执行系统核实，避免重复提交。

Ethereum 和本地链 31337 上的 Router02 与标准 V3 均支持[同 nonce 交易复查](#同-nonce-交易复查)。

Router02 还会复核仅调整 EIP-1559 费率的替换交易。付款人、交易序号、目标、调用数据、原生币金额、Gas 上限及访问列表等执行条件必须与原模板一致。页面单独核算替换交易的实付、实收、未用输入、剩余授权和执行费。原交易仍显示暂无回执。若钱包修改了兑换路线、收款人或其他执行条件，页面只列出同序号交易供另行核实。

调整费用后，实际支出可能超过原先的网络费预算。只读核账不会改变原交易模板，也不会授权新的签名或广播。替换交易的收录结果无法独立证明最终性。

需要交叉核对时，在「Router02 外部交易核账」中[用第二个节点复查收录区块](#用第二个节点复查收录区块)。两个节点各自核对交易、每一跳的兑换量、整块回执和余额。两边结论不一致时，页面停止核账。若有上次查询的区块号和哈希，可一并填写，复查该区块是否仍在规范链上。

#### Ethereum 交易与回执收录核验

在 Ethereum 和本地链 31337 上核对已收录的 Router02 或标准 V3 兑换时，每个参与核账的节点都要支持 `eth_getBlockByHash` 的完整交易查询。页面按区块顺序重建签名交易和回执，核对交易根、回执根，以及目标位置的签名字节。页面也会重算收录块与父块的区块头哈希，并按高度复查。成交与回滚都要通过这些检查。缺少完整数据或复查不一致时，核账停止。

节点还须支持按区块哈希调用 `eth_getProof`。页面分别对照父块和收录块的状态根，核对付款人的原生币余额、nonce 和空代码，并检查执行器、工厂、路径上每个池与代币的合约运行码。缺少任一账户证明时，页面无法确认结算结果。

页面还会核对付款人的卖币余额和收款人的买币余额。每个节点都须提供两个区块各自的代币账户和余额存储证明。页面根据已核实的合约布局计算存储键，对照状态根验证余额，再与 `balanceOf` 读数和整块转账净额比对。零余额也需要证明。即使两个节点给出相同的错误读数，也无法通过这项检查。

Ethereum 历史样本覆盖 DAI、WETH 和 USDC 的指定运行码。隔离账本另有标准 V3 和本地链 31337 的测试代币。卖币或买币的布局无法识别时，核账停止。即使执行器获准，页面也不会为未知布局开放广播。其他链沿用各自的核账规则。证明只覆盖两个区块结束时的状态，不能单独证明区块已获共识最终确认。

Ethereum USDC 仅支持区块 26511767 留存的代理与实现版本。代理地址不变也可能发生升级。页面核验代理的实现地址槽以及实现账户的代码哈希，版本不匹配时停止操作。该版本的余额存储字包含黑名单标志，最大整数授权也按实际扣款递减。

从仓库根目录运行 `node frontend/test/router-usdc-history.mjs` 复核历史状态证明，运行 `node frontend/test/router-usdc-runtime.mjs` 在隔离环境验证归档运行码。历史证明只说明指定区块的状态，不保证当前主网仍使用相同实现。

在仓库根目录执行 `node frontend/test/router-storage-history.mjs` 可离线复核 Ethereum 区块 26439090 的 DAI 和 WETH 余额。脚本读取本地归档的区块头、运行码和账户及存储证明，同时检查余额、所有者、链和代码不匹配的情况。这些是历史状态读数，不能证明该区块发生了这笔兑换。

#### 兑换后还剩多少授权

对于以上已收录的交易，页面分别查询父块和收录块结束时，付款人允许路由合约使用的卖币数量。每次查询都要核对 `allowance` 读数和对应的链上存储证明。有限授权在成交后按实付扣减，回滚时应保持原值。指定版本的 DAI 和 WETH 在授权为最大整数时保留原值。核账结果反映收录块结束时的状态，之后的转账或授权交易仍可能改变它。

未用输入上限等于本笔允许的最高输入减去实付。例如最高输入为 100、实付为 90、父块末授权为 150 时，未用输入上限是 10，收录块末授权是 60。两者都不表示发生了退款。

同块中出现该付款人给同一路由合约的卖币授权事件，或其他交易也从该付款人转出卖币时，页面会停止核账。此时即使块末差额正好等于本笔实付，也不能确认这笔兑换单独消耗了多少授权。

运行 `node frontend/test/router-allowance-vm.mjs` 可在本地 Ganache 验证归档中的 DAI 和 WETH 运行码。测试在隔离账本设置初始余额，执行有限授权、最大授权、转账与回滚，检查同块中再次授权的情况。不会向公网发送交易。

#### Router02 浏览器签名后的隔离结算

完成上节构建后，在仓库根目录执行以下命令。需要本地 Ganache 和上述浏览器依赖。不要连接个人钱包或使用真实资金。

```sh
(
set -e
out=$(mktemp -d "$PWD/integration/artifacts/local/router02-settlement.XXXXXX")
unset XONE_EVM_PATH_CASE
XONE_EVM_PREPARED_BROWSER_OUTPUT="$out/single" node frontend/test/evm-prepared-browser.mjs --local-settlement
for mode in EXACT_IN EXACT_OUT; do
  for hops in 2 3; do
    for reverse in false true; do
      id="$mode-$hops-$reverse"
      XONE_EVM_PATH_CASE="$id" XONE_EVM_PREPARED_BROWSER_OUTPUT="$out/$id" \
        node frontend/test/evm-prepared-browser.mjs --local-settlement
    done
  done
done
)
```

页面只负责签名请求、核验与下载。指定 `--local-settlement` 后，独立测试程序读取下载的原始字节，在隔离链上重建样本账户和合约状态，分别运行成交与回滚分支。核对交易哈希、逐跳事件、付款人扣款、收款人到账、未用额度及 Gas 费。重建环境的区块头与原成交区块不同，链上费用按本次执行的回执核算。两个分支互相隔离，均不向公网提交。

多交易分支把兑换放在三笔交易的中间。隔离测试账户在兑换前向付款人转入 7 个输入代币最小单位，在兑换后向收款人转入 11 个输出代币最小单位。核账程序核对整块回执顺序、累计 Gas 和日志位置，按本笔兑换事件计算交易金额，再用整块转账净额复核前后余额。即使兑换回滚，两笔额外转账也会生效，核账程序会将它们从兑换金额中排除。

在多交易 ExactOut 分支中，测试程序在父块取证前把隔离账本上的卖币授权设为本次输入上限，以检查有限授权的扣减和回滚。该设置仅用于本地测试，未修改原始归档。

多交易分支还会在新页面中重新导入核账包。测试适配器把隔离链的父块和成交块映射到样本快照后的两个高度，重算父块与收录块的哈希，使用隔离链实际回执和历史余额，另行模拟无回执、余额异常与区块重组。该映射仅供界面联调，不证明原网络上的区块连续性。

当前 Ganache 在生成回执根时把回滚状态编码为 `0x00`，而规范的零值 RLP 编码为 `0x80`。Router02 和标准 V3 隔离测试会独立复算原始根，确认原回滚块被拒绝，再用规范编码重建测试块核对回滚费用。报告保留原块哈希，重建块只用于受控测试。生产核账不会替节点修改回执根。

### EVM 外部钱包核签

浏览器钱包仅签名时，Base Slipstream、Base V3 拆单、Avalanche LFJ、Pancake V3、标准 V3、Router02 和 DirectV2 都会在钱包返回后重复只读预检。请保持页面和钱包网络不变，等待复查结束。复查只使用未签名的调用参数，页面不会再次请求签名。

如果钱包节点报告链头回退、同高度换块，或链头推进后查到原高度的区块哈希已改变，页面会停止交付签名。余额、授权、nonce 或模拟结果不再满足交易条件时也会停止。请检查钱包记录后重新取价。页面无法撤销钱包已生成的签名，签名后的复查也不能保证打包时状态不变。

管理员可在「交易回执」中展开「EVM 外部钱包核签」，处理 Base Slipstream 单池、Base V3 双池拆单和 Avalanche LFJ 单池或双跳。请使用受信任的 Router。远程连接使用 HTTPS，本机回环地址可用 HTTP。

Base 单池仅支持指定的 WETH/USDC Slipstream 池，需要 Router 单独配置 `api.base_slipstream_execution`。请核对原报价的调用者、收款人、方向和金额。ExactOut 的最高输入可能高于预计支出，核账时以实际支出计算授权扣减。

1. 在主报价表单填好币对、金额、付款人、收款人和滑点。核签面板选择相同网络，填入 Gas 上限、最高单价和优先费上限。费率单位为 wei/Gas。可提前连接浏览器钱包。
2. 点击「获取报价并复查费用」，页面将请求新交易报价，用这笔报价复查费用并展示交易，等待你核对执行器、付款人、收款人、代币、金额和期限。Base 使用报价区块估算，Avalanche 复查单个节点的最新状态。这一步不会请求钱包签名。
   - 如需沿用有效报价，可选择当前交易报价，再点击「复查费用与交易」。若仅粘贴同一 Router 上的其他报价 ID，页面没有原报价可供比对，请自行对照原始交易条件。
3. 选择以下一种签名方式。**不要输入私钥或助记词。** 交易原文可用于广播。签名后请再次确认 Router 地址和交易内容，点击核签才会发给 Router。默认只核签。只有显式勾选登记并核验成功，才会将本次绑定保存到已配置的 Router 日志中。
   - 浏览器钱包支持 `eth_signTransaction` 时，可在取价前点击「连接 EVM 钱包」。当前交易报价的付款人和网络须与钱包匹配。点击「请求钱包仅签名」后，页面先通过钱包节点只读复查，检查通过才会请求签名。请在钱包内再次核对并批准。页面在本地核对交易字段和签名人，核对通过后填入交易哈希和原文。
   - 钱包不支持仅签名或没有当前报价时，下载未签名交易，交给外部钱包核对并签名，再填入钱包给出的交易哈希和完整的十六进制 Type 2 已签名交易。
   - 两种方式在发送原文前都会重新计算 Keccak-256 交易哈希，并从签名恢复付款地址。交易字段、哈希或付款人不符时页面会停止提交。Router 收到后会再次核验。
4. 核签结果中的费用是估算值。Avalanche 要求余额覆盖最高预留。Base 预览时会提示余额是否不足以支付预估费用，核签后再复算最高资金需求。Base 余额不足时仍可核签和登记，请在广播前确认资金充足。
5. 核签与登记不会广播。登记成功后，点击「核对本笔回执」可直接用交易哈希和绑定摘要查询，无需翻页。外部钱包提交的必须是同一笔已签名交易。更换 nonce、费率或交易内容会改变交易哈希。

#### Base 和 Avalanche 可选广播

[静态部署白名单](src/registration-policy.js) 默认空。部署方审核执行器后，可按网络 `chainKey`、适配器版本 `adapterVersion`、执行器地址 `target` 和运行时代码摘要 `codeSha256` 配置允许的组合。只有当前报价在本页通过浏览器钱包签名、核签并登记后，才可能出现广播选项。手动填写或编辑哈希、原文后无法在此广播。Base 核签后若余额不足以覆盖最高资金需求，页面也会关闭广播。

核对交易条件和哈希，确认未在其他渠道提交后，单独勾选确认并点击「广播已登记的真实交易」。页面复查钱包、执行器、nonce、余额、授权与模拟收付，向钱包节点提交一次。执行失败也可能扣费。收起核签面板、取消、报价过期或切换账户会清除待提交的签名原文，已发出的请求无法撤回。

页面在提交前将交易哈希和公开核账资料保存在本机，与其他 EVM 广播共用同源账户和 nonce 锁。锁无法协调其他浏览器或外部钱包。若结果为 UNKNOWN，请勿重复提交。刷新后展开「找回 EVM 交易」，选择原网络，确认 Router 地址，再点击本机记录的哈希核对回执。

报价过期后仍可复查已登记的交易。页面保留本次核签的交易条件用于对账，不保留签名原文。待打包时核对 nonce 和 Gas 参数，收录后核对实际费用，成交时对照最大支出和最小到账。核对失败时请先确认交易哈希和节点观察结果，避免重复提交。

刷新页面后，通过「找回 EVM 交易」查询列表并点击「核对回执」。新版 Router 可从版本 12 的登记记录恢复核签时的预计收付、执行限额和费率。页面会标明对照信息的来源。如果当前页面也有核签预览，两份数据必须一致。版本 11 的旧记录仍可核对回执，刷新页面后无法恢复预计金额。

仓库示例配置的 `routing.quote_ttl_ms` 为 5000。可以先填写费率再获取交易报价。钱包确认期间仍可能超时，报价过期后须重新取价并核对新交易，旧签名不可直接套用。服务端仍会检查报价有效期和链状态。

#### 钱包节点复查

浏览器钱包会收到待签名的交易参数，包括收付款人和交易金额。页面通过钱包节点核对报价区块，并以该节点的最新区块哈希固定执行器代码、账户 nonce、原生币余额和 `eth_call` 模拟。待打包 nonce 也必须与模板一致。页面检查执行器代码的 SHA-256 摘要、Gas 上限与基础费，并逐项对照模拟返回的支出、到账和双跳中间币退款。钱包节点与 Router 可能使用相同的上游，复查通过不代表获得了独立节点见证或最终性证明。

页面也会用未知区块哈希检查节点是否按要求选择区块。节点忽略指定哈希、无法明确报告区块不存在、复查金额不一致或报价已过期时，页面会停止请求签名。Avalanche 还会核对 Router 最近一次复查的区块。钱包节点只读复查最多等待 10 秒，报价有效期更短时仍按报价期限执行。

签名前要求钱包节点的余额至少覆盖 Gas 上限乘以最高单价。Base 还会计入未签名交易的 L1 数据费和预估运营费，签名后应再次核对最高资金需求。下载未签名交易的手工流程不经过浏览器钱包节点，请在外部钱包自行核对。

### 找回 EVM 交易

在「交易回执」中展开「找回 EVM 交易」，选择 Base 或 Avalanche。此入口供管理员核对同一 Router 中通过 `persistBinding` 登记的交易，可能包含其他钱包的记录。登记只说明 Router 已核对外部签名与交易绑定。签名和广播由外部钱包完成。

查询首页和翻页只读本地日志，每页最多四笔，按交易哈希升序排列。刷新时区分原记录和本次节点观察。遇到限流或超时中断时，下一页从最后一笔已尝试的交易之后继续。单项失败时请检查提示，再单独核对该笔。交易未被节点观察到时，无法据此判断是否已经广播。

单笔核账使用登记的交易哈希和绑定摘要，向 Router 查询并保存观察结果。成交金额以代币最小单位显示，原生网络费以 wei 显示。回滚仍可能产生网络费。节点显示交易已收录后，仍需单独核对最终性。

可选检查会增加节点读取量。Base 可核对逐池余额，Avalanche 可核对授权额度。状态证明、代币证明和终局检查有额外的区块位置和节点要求。已保存的检查不会因取消勾选而关闭。详见 [Router 的交易跟踪说明](../dex-router/README.md)。

### Uniswap V3 本地模拟与交易模板

当 Router 为当前池提供原版 SwapRouter 本地执行能力时，填写付款人、收款人和金额，勾选「本地模拟并构建 Uniswap V3 交易模板」。点击「模拟并构建 V3 模板」后，页面请求本地执行并核对返回的交易。费用参数取自 Router 的本地执行环境。

Ethereum 用户可先[单独准备卖币授权](#单独准备卖币授权)。授权复查只模拟授权调用。授权确认后，请重新取价并重建模板，使用新 nonce 和当前额度复核完整兑换。下载的授权文件可用于[外部钱包授权后核账](#外部钱包授权后核账)。

Base 和 OP Mainnet 使用「构建 V3 历史回放模板」。签名前页面显示执行费、L1 数据费及适用的运营商费预留上限。钱包节点的最新块必须仍是模板绑定的源块，付款人余额须覆盖总上限。钱包签名后再核对区块和资金，由 Router 依据完整签名交易执行历史模拟。核账只接受模板指定的后继块，分别核对各项费用和付款人净扣款。应使用与该历史环境匹配的受控节点。当前公网节点已经越过源块时不能用旧模板签名。

模板中的 `rollupAttributesCalldata` 保存后继块的公开 L1Block 费用属性。浏览器校验其 SHA-256，并按链和执行时间确定分叉规则。签名前按最大签名长度计算费用上限，签名后按完整交易字节与实际用气量核对费用。回滚交易也要支付网络费。付款人同时接收部分费用时，页面按扣除返还后的净额核对余额。

旧版 Base 和 OP 标准 V3 模板只含属性摘要，缺少复算所需的字节，无法用于新版核验。请保留原始记录，并在相同的历史环境中重新构建。新模板的摘要会变化。费用复算不能证明历史环境与主网状态一致。

检查路径、收款人、最高扣款、最低到账、授权对象和期限后，可点击「下载交易模板」。拆单使用一笔 `multicall`，每条路线有独立的成交限制。固定输出时应核对授权能否覆盖最高付款额。模板不会签名或广播，模拟费用和账户状态仅适用于所选本地环境。实际提交前仍需用钱包核实最新授权、余额、nonce 和费用。

模板生成后，可在安全连接下点击「发送交易到钱包节点只读复核」。钱包节点会看到付款人、收款人和完整交易数据。页面无需连接账户，也不会请求签名或广播。仅在你愿意向该节点披露交易时使用此功能。

页面核对报价区块，在钱包节点返回的最新区块按哈希查询合约代码、余额、授权和 nonce，模拟完整交易并逐条比对返回金额。节点需支持 EIP-1898。若区块发生变化、节点忽略区块哈希、待处理 nonce 不符或报价过期，复核无法通过。检查结果仅适用于显示的区块。下载文件仍是本地模板，不能据此确认最终到账或实际链费。

Polygon 和 Avalanche 的标准 V3 模板使用各自的本地执行模型。钱包复核会比对创世区块、报价区块的状态根和基础费。模型仅覆盖标准代币和 SwapRouter 调用，不能用来确认整条链的费用规则或最终性。

#### 提交前核对外部钱包签名

如果 Router 为所选路线开放管理员核签权限，可在模板有效期内核验外部钱包签名。签名原文可以直接用于广播。仅在信任当前页面、Router 及其代理时继续。请勿填写私钥、助记词或钱包密码。

先核对 Router 地址、网络、付款人与收款人、代币、交易限额、nonce 和费用。可选用以下一种方式，核签成功后再保存带交易哈希的核账包。

- 浏览器钱包支持 `eth_signTransaction` 时，勾选本次授权，点击「请求钱包仅签名并核验」。页面检查当前账户和网络，通过钱包节点复核模板后才请求签名。如果钱包不支持仅签名，流程会停止。
- 已在其他钱包签好交易时，填入十六进制原文，勾选本次授权，点击「复核模板并核验签名」。

两种方式都会在本地比对已签交易字段和原模板，按链 ID 和交易类型重建签名消息，恢复签名人地址。仅当地址与付款人一致时，页面才会将已签原文、交易哈希和模板摘要发给 Router 再次核验。请核对返回的交易哈希与外部钱包记录一致。核签不会提交交易。

通过本页请求钱包签名且核签成功后，可在报价有效期内点击「下载已核签交易原文（一次）」。下载前会再次检查钱包账户和网络。文件内容为十六进制交易原文，请妥善保管。一次下载只限制当前页面的取回次数，不能阻止复制或提交。页面清空或报价过期都不能撤销已经交出的签名。报价过期后须重新取价。

#### 标准 V3 可选广播

默认关闭。通过生产准入并获得部署授权后，管理员可在 [v3-policy.js](src/v3-policy.js) 的 `approved` 中配置 `chainKey`、`target`（SwapRouter 小写地址）与 `codeSha256`（运行码 SHA-256，64 位小写十六进制）。每条路线的每一跳都必须匹配同一执行器和工厂。Base 和 OP Mainnet 目前只按固定区块验证历史签名交易，不使用历史费率为新交易开放广播。

仅当标准 V3 本地模拟通过、浏览器钱包签名已由 Router 核验且部署匹配时，才可选择广播。手工输入签名只用于核验。请先保存绑定交易哈希的核账包、摘要和哈希。下载签名原文会清除本页的广播选项。若选择广播，请核对付款人、收款人、限额及完整网络费用，单独勾选授权并点击「广播已核签的真实交易」。页面再次核对模板、账户和钱包节点状态，向钱包节点提交原签名一次。交易失败仍可能扣费，停止等待不能撤销已发出的交易。

广播与 Router02、DirectV2 共用同源下的链、付款人和 nonce 锁。页面在发送前保存核账包、摘要和交易哈希，不保存签名原文。记录仅限当前浏览器，清除网站数据、换设备或跨来源时不再提供防重保护。节点返回相同哈希时显示 `SUBMITTED`，否则按 `UNKNOWN` 复查，不自动重发。刷新后可在「Uniswap V3 外部交易核账」中选择本机记录，先核对另存的摘要和交易哈希，再点击「只读核账」。本机记录不能证明已成交。

#### 核对外部钱包提交的 V3 交易

Ethereum 上签名和提交前需要[钱包资金证明](#ethereum-钱包资金证明)，已收录的交易还需通过[交易与回执收录核验](#ethereum-交易与回执收录核验)。

生成模板后，点击「下载 V3 核账包」，另行保存页面显示的核账包 SHA-256 摘要。文件含报价、付款人与收款地址、交易模板和所用池的信息，请妥善保管。核账时请使用原先保存的摘要，避免从待核对文件中复制。保留原始文件，重新格式化 JSON 也会改变摘要。

钱包签名或手工导入签名通过 Router 核验后，再次下载的核账包会包含该笔交易的哈希，不含签名原文。请为这个文件单独保存新摘要。哈希只能标识已核验的交易，不能证明交易已提交或成交。

在「Uniswap V3 外部交易核账」选择核账包，填写对应的原文件摘要。包内已有交易哈希时可将交易哈希栏留空。另填的哈希须与包内一致，否则页面会在查询节点前停止。使用旧核账包或核签前保存的文件时，仍须填写外部钱包提供的交易哈希。

点击「只读核账」。即使页面已刷新或报价已过期，也可以查询已提交的交易。核账不会恢复交易权限，不会发起签名或广播。钱包节点将收到交易哈希和相关地址，需支持按区块哈希读取历史状态。

节点返回交易时，页面会从传统 EIP-155 或 EIP-1559 交易的签名中恢复地址，并与模板付款人和节点报告的发送人逐一比对。即使两个节点返回相同的地址，只要与签名不符，核账也会停止。

交易所在区块有多笔交易时，页面会向钱包节点查询整块回执。若节点明确不支持批量查询或按哈希查询整块回执，会按交易哈希逐笔读取，同时最多发出 6 个逐笔请求。每块最多支持 4096 笔，核账超时为 15 秒。核账时先检查交易顺序、累计 Gas 和日志位置，再把目标交易的 Swap 和标准 ERC-20 Transfer 事件与兑换路线比对。通过全块转账净额核对区块前后代币余额，其他交易的代币转账不会计入本次兑换。

如果代币的余额变化无法用标准转账事件解释，或付款人的原生币余额与 nonce 变化无法归因于本次交易，页面会拒绝确认。未用额度是扣款上限减去实付金额，不代表发生了退款。交易回滚时仍会消耗 Gas。查不到回执不能证明交易未提交，请先向外部钱包确认，避免重复提交。单节点结果仅反映查询时的区块，未确认最终性。

#### 查不到 V3 回执时

页面会按交易哈希查询交易，并在最新规范区块按区块哈希读取付款人的链上 nonce。核账结果只描述本次查询时节点看到的情况。

- 节点看到待打包交易时，页面核对交易与模板、签名字段和哈希。交易仍可能被移除，不能据此确认成交。
- 节点查不到交易且链上 nonce 已超过模板 nonce 时，说明该序号已使用。请在钱包中查找同一账户和序号的交易，核对交易哈希及回执。仅凭序号无法判断原交易已成交、已回滚还是被替换。
- 节点查不到交易且序号尚未使用时，提交状态未知。请向提交方查证，不要直接重发。

#### 同 nonce 交易复查

在 Ethereum 和本地链 31337 上，原交易缺少回执时，钱包节点还须提供付款人账户证明。页面重算链头哈希并验证 nonce。若 nonce 已被消耗，页面从首次观察到的链头沿父块最多回查 16 个候选块，止于报价块。找到 nonce 变化的区块后，核对整块交易根、回执根及候选交易的签名。只有付款人和 nonce 均匹配、交易哈希不同，才显示另一笔交易的哈希、区块号和区块哈希。

超过回查范围或没有找到匹配签名时，仅报告已消耗的 nonce。缺失必要证明或双节点结论不一致时，停止核账。另一笔交易被收录不能证明原兑换已成交，页面不会自动重发。

标准 V3 可以单独核对只调整费用的替换交易。受 EIP-155 链 ID 保护的传统交易只允许改变 Gas 单价，Type 2 只允许改变费用上限或优先费上限。交易类型、链、付款人、nonce、Gas 上限、目标、转账额和调用数据都必须保持不变，不能增加访问列表。不同调用只显示交易线索。

原交易仍为 `PENDING`。替换交易按自己的签名和收录区块核对成交或回滚，分别列出实耗、实收、未用输入额度、剩余授权和执行费。实际执行费超过原 Gas 预算时显示提示。如果付款人同时是区块费用接收方，只有整块仅此一笔交易时才核账，并单列扣除优先费收入后的净扣款。即使双节点核对一致，也不据此判断替换交易已最终确认。

查询期间可以正常出块。单次核账采样的最低和最高链头相差最多 16 个区块，双节点之间的高度差也计入这个范围。页面按高度核对区块哈希和父子关系，在新链头复查付款人的 nonce、目标交易和回执。两个节点高度不同时，还会比对共同区间的区块。

超过上述范围、节点不支持按区块哈希读取、链头回退、区块冲突或交易状态变化时，请稍后重查。双节点的判断不一致时，页面不会选取其中一方作为结论。

#### 用第二个节点复查收录区块

在「Router02 外部交易核账」或「Uniswap V3 外部交易核账」中启用第二个节点。填写与钱包使用的服务独立、支持跨域读取的 HTTPS RPC 地址。请使用无需凭据的地址。点击核账会将交易哈希、相关地址和历史状态查询发送给两个节点，任一节点核验失败都会停止双节点核账。

交易已收录时，页面比较两边的核账结果，并以首次观测到的较低 `finalized` 高度作为共同检查点。Ethereum 和本地链 31337 上，两个节点的标签都达到收录高度时，还要分别重算从收录块到各自首次检查点的区块头，逐块核对父块链接。任一端相距超过 128 块时只报告高度，不认定已覆盖。两个地址可能共用上游，节点报告也不能替代链的共识证明。暂无回执时无法判断标签覆盖。

若保留了同一笔交易之前的收录记录，可同时填写原区块高度和区块哈希。请与本次结果对照。旧哈希不再对应该高度时，当前回执可能已改到另一块，也可能暂时查不到。此检查只能判断所填区块当前是否仍在规范链上，无法证明交易曾在该块收录。

### V4、Infinity 和 Curve NG 未签名交易模板

只对当前报价视图已配置执行器的单池路线开放下载。Uniswap V4 和 Pancake Infinity CL、Bin 支持 ExactIn 与 ExactOut，Curve StableSwap NG 仅支持 ExactIn。前端从报价和池元数据重建合约调用，核对执行器、付款人、收款人、资产、限额、期限和费用。Curve NG 的买卖索引取自池的完整资产列表。

ERC-20 的授权额度按最高可能扣款展示，钱包当前授权仍须另行确认。原生币不需要 ERC-20 授权。原生币 ExactOut 交易随调用发送付款上限，成交时合约将差额退回调用者。模板仅说明退款规则。下载不会签名或广播，也不能证明交易已成交。

在仓库根目录复验以下样本。测试使用真实报价接口和本地模板构造函数，执行器配置用于测试，未连接链上执行器。设置 `XONE_SINGLE_CHROME=1` 可用本机 Playwright 增跑 Chromium 检查。

```sh
export XONE_SINGLE_BROWSER_DIR=$(mktemp -d "$PWD/integration/artifacts/local/single.XXXXXX")
(cd dex-router && RUST_MIN_STACK=16777216 cargo test --locked -p xone-quote-api --lib -- v4_execution::tests curve_ng_execution::tests) &&
node --test frontend/test/single-build.test.js
```

本机装有 Chrome 和 Playwright 时，运行 `node frontend/test/single-download-browser.mjs`。它在浏览器中加载实际页面，回放上述样本，对照下载文件并检查篡改和到期后的拒绝行为。可用 `PLAYWRIGHT_MODULE` 指定 Playwright 模块路径。

### Trident 未签名交易模板

当同一报价视图的池支持 Trident 构建时，前端从 `/v1/quote-options` 读取执行器、路径依赖和 TWAP 标志，并按报价重建 `TridentShareSwap` 调用。下载前核对目标地址、收款人、池序、金额、期限、逐跳结算、费用及授权。ExactOut 的授权需要覆盖最高付款额，即使固定块模拟按预计扣款已能成功。执行器额外收费为零，池内费用和网络费仍须分别查看。

在仓库根目录运行以下命令可用当前 Rust 报价和构建代码生成双向样本，再交给前端复验。样本中的节点观察值受控，命令不签名也不广播。设置 `XONE_TRIDENT_CHROME=1` 可额外运行 Chromium 检查，需要本机可用的 Playwright。

```sh
export XONE_TRIDENT_BROWSER_DIR=$(mktemp -d "$PWD/integration/artifacts/local/trident.XXXXXX")
(cd dex-router && RUST_MIN_STACK=16777216 cargo test --locked -p xone-quote-api --lib trident_execution::tests) &&
node --test frontend/test/trident-build.test.js
```

## 测试

```bash
npm run check
npm test
```

真实浏览器联调工具：`frontend/test/browser.mjs`。它使用显式测试 harness 启动生产 Api handler 和数学内核，读取受控原 SBF 账户银行，浏览器请求不使用预制报价响应。运行前先构建：

```bash
cargo +1.90.0 build --locked --manifest-path ../dex-router/Cargo.toml -p xone-quote-api --example frontend_harness
```

需要本机 Playwright Node 模块和 Chrome；可用 `PLAYWRIGHT_MODULE` 指向模块目录，再运行 `node test/browser.mjs`。统一复验入口见 `make -C ../integration quote-execution-current-check`。测试包括报价、实际账户检查、待签名下载、坏账户拒绝、异步竞争、状态撤销/恢复、自动报价和移动布局。所有签名/执行对照仅在本地 LiteSVM 使用确定性测试密钥完成，不发送公网交易。

账户创建与模拟复验：`make -C ../integration account-preparation-current-check`。测试用的模拟 RPC 实际启动固定原 SBF 的 LiteSVM 模拟，不用预制成功报价；另对实际浏览器下载字节本地签名执行，核对租金、收付、后状态以及 swap 失败时创建账户一并回滚。

独立运行Rust执行准备测试时，需安装`solders==0.29.0`，或用`XONE_SOLANA_PYTHON_PATH`指向已安装该版本的目录。服务测试使用自身`test/tools`中的模拟worker和自身fixture，不引用相邻服务的测试源码。统一验收工具会先验证已固定运行时摘要，再传入对应本地依赖目录；依赖、原始银行和运行报告均不提交仓库。

## 输入 WSOL 的原生 SOL 补资

Meteora 单池报价的输入 Token 必须仍为 WSOL。勾选“输入为 WSOL 时用 SOL 补足余额”后，`/prepare`发送`wrapSourceSol=true`：

1. 验证输入确实为经典 Token program 的 WSOL，现有账户需归caller所有且余额/backing一致。
2. 输入账户缺失时，只允许caller的规范WSOL ATA；加入CreateIdempotent。
3. 按`requiredInput - existingWsolBalance`的正差额加入System transfer和SyncNative，再执行swap。
4. payer必须能覆盖全部SOL包装金额、账户租金和交易费，任一不足都会阻止下载。

ExactOut按执行计划最大输入上限（结合报价与滑点、且不超过请求预算）准备资金，因此原程序实际扣款较少时会留下WSOL。响应通过`wrapLamports`、`sourceAccountCreation`、`expectedResidualWsol`、`sourceWsolRetained`和`totalFundingLamports`单独展示；不会自动关闭已有账户或把WSOL余额当作已退回SOL。关闭/unwrap与真正的钱包提交仍需后续模板。

补资和swap属于同一笔待签名交易。只读模拟以“原WSOL余额+注入SOL”对比最终WSOL余额核对实际扣款，不会把包装动作误计成兑换收益。参考测试核对真实SOL扣款、WSOL backing、实际Token到账和失败时完整回滚；无公网交易。

复验入口：`make -C ../integration native-funding-current-check`。独立测试数据恢复工具为`integration/tools/ci/meteora-wsol-bank.py`，需要已有固定原程序银行/运行时依赖；测试数据和下载包仍保留本地。

统一验收将每次浏览器下载文件与三类原程序执行记录保存在独立运行目录，防止复验覆盖历史凭证；单独运行参考脚本时可用第二个命令行参数指定输出JSON路径。


临时WSOL结算（阶段60）：输入WSOL可显式选择“隔离临时账户并退回剩余SOL”，同时勾选包装且不指定源账户；输出WSOL可选择“解包为SOL”，要求caller与recipient相同、不指定目标账户且不创建收款ATA。两种操作只关闭本次新建的seed账户，界面分别显示关闭转回总额、其中退租以及预计payer SOL净变化，已有WSOL账户不关闭。报价仍以WSOL为Token，执行准备明确标注原生SOL结算。

复验入口：`make -C ../integration temporary-wsol-current-check`。真实Chrome下载的两种unsigned交易另在受控原程序银行执行，检查实际余额、已有账户不变及失败回滚。公网签名广播、Token2022创建和其他协议交易模板继续按进度文档推进。


Token2022收款ATA（阶段61）：对已经接入的Meteora转账费版本，可勾选“缺失收款ATA时加入创建指令”，程序按实际Token程序派生地址和扩展长度计租金。页面展示Token2022转账费及182字节账户长度，模拟到账为扣费后可用数量。该选项可与隔离输入SOL退款组合；总预付租金与临时退租分别展示。其他未知Token2022扩展仍拒绝。

复验入口：`make -C ../integration token2022-preparation-current-check`；数据恢复工具为`integration/tools/ci/meteora-token2022-execution-bank.py`，需已有固定原程序银行/运行时。


协议视图与执行层（阶段62）：链/池元数据新增版本化能力和protocolViewId，报价返回实际protocolViewIds；页面同时核对父视图与协议视图，并显示能力版本/执行阻塞原因。Raydium CPMM creator经典SPL新增有限独立ExactOut报价，当前仍未开放其交易准备。Meteora既有账户/WSOL/Token2022准备逻辑已迁到独立xone-execution-preparation组件，页面和下载格式保持兼容。

统一复验：`make -C ../integration pipeline-foundation-current-check`。六阶段整体进度见主开发进度文档，能力标签为false的协议执行项仍是未完成项。


Raydium CPMM执行准备（阶段63）：经典SPL已有输入/输出账户可检查、生成ExactIn/ExactOut unsigned交易并进行RPC模拟；缺失账户仍阻塞。该协议的自动建户和SOL包装/解包尚未实现，界面会禁用对应选项。前端也会在元数据刷新时核对协议能力视图，版本变化撤销旧报价/下载。

复验：`make -C ../integration raydium-preparation-current-check`；本地数据恢复工具为`integration/tools/ci/raydium-execution-bank.py`，依赖已有保留原账户银行/原native参考。


独立本地SBF模拟（阶段64）：配置Router的api.solana_runtime_manifest后，当前池存在匹配银行时可在执行准备完成后点击“独立本地模拟”。返回实际输入/输出、CU和证据摘要；这是原SBF执行受控本地bank，普通RPC模拟与生产资格仍分别标识。更换报价、账户或准备选项会清空旧证据；接口不签名、不广播。

生成测试manifest：`python3 integration/tools/ci/solana-sbf-runtime-manifests.py`（在项目根目录执行），需已有固定原银行/运行时；复验`make -C ../integration solana-independent-current-check`。


### Solana 钱包签名与提交

连接支持 Wallet Standard 仅签名功能的钱包，完成报价、交易准备和独立本地模拟后，点击「仅请求签名」。请在钱包中核对后确认。浏览器要求安全上下文和支持 Ed25519 的 Web Crypto，核对单签交易的付款人、钱包公钥和原始消息后在本地验签。无法完成本地校验时，页面不会把签名交易发送给 Router。

本地验签通过后，页面会将已签名交易发送给当前 Router 复核。请只连接受信任的 Router，持有完整签名交易的人可以广播它。页面核对返回的签名、消息和整笔交易的 SHA-256 摘要以及准备和模拟证据标识。重新签名时须重新确认币种、数量和收款方，提交由单独操作触发。发送默认关闭，按链显式配置。页面清除签名不能撤销钱包已生成的签名。

新交易提交时，页面根据原始模拟证据和钱包签名推算预期的复算摘要。Router 用签名原文执行[提交前复算](../dex-router/README.md#solana-签名交易提交前复算)。页面核对回执中的摘要，并把本地模拟的收支、费用与计算量和实际成交分开展示。提交响应不确定时，按原签名刷新回执。

确认发送时，当前标签页先按 Router 地址在会话存储中记录最近一笔交易的签名、交易意图和中间账户的摘要、原计划的收付限制、中间账户创建标记及校验值。意图摘要包括预期复算摘要。恢复记录不含已签名交易原文、账户明细或访问凭据。重载、切回原 Router、手动刷新或翻页时，页面用这份记录比对同一签名的回执。从首次收到成交回执起，页面核对最低到账和付款上限，ExactIn 还要求实际输入等于指定数量。首次核对最终确认或失败的回执后，页面还会保存终态摘要，允许后续补充首次见证，拒绝替换结算结果或已有见证。

新签名的会话记录还保存报价至账户采集区块的摘要和准备时已选定的主节点指纹。页面将这些信息与回执中的 `feePreflight.finalizedBlockReview` 比对，首次收到有效记录时固定该复核摘要，即使还在等待成交。提交前使用双源时，最终成交或失败回执必须由同一对节点核对并附带区块见证。页面分别显示提交前复核和结算结果，旧会话、旧回执不会补造这项记录。

第 3 版签名会话还固定账户采集块的槽、哈希和父块信息摘要。第 4 版回执的双源核账必须提供从账户块到交易收录块的父链，最多 160 条链接。页面逐条比较父槽和父哈希，允许跳槽，拒绝重复区块、错误起点和缺失的链接，显示回溯条数。旧版会话仍按原证据核对。

新版 Solana 双源终局见证还核对两个 RPC 返回的 finalized 区块哈希、父区块哈希、父槽和完整有序签名列表。页面显示区块哈希、父槽及签名位置（从 1 开始）。日志保存签名列表摘要，重启时复验见证，页面校验字段并锁定首次见证。旧版双源见证只显示回执核对结果。双源一致不证明两个节点属于独立故障域，也不等于独立验证共识最终性。

在历史记录中选择已有双源终局见证、尚无区块信息的回执，点击「双源复核区块」可向当前 Router 发起 `GET /v1/transactions/{signature}?verifyBlock=true`。普通刷新不会主动升级。页面核对原节点指纹、交易结果和 `legacyObservationHash`，再由旧摘要与区块证据重算新见证摘要。复核失败保留原回执，可重试。已固定在当前浏览器会话中的旧见证只允许沿该摘要关系升级一次，升级后拒绝缺失或替换区块的回执。复核不会重新签名或广播。

旧版记录只能按签名查询，页面会提示无法核对原签名意图。若记录损坏或与 Router 不符，页面停止自动恢复与历史查询，请先通过钱包核实，避免重复发送。存储写入失败时，页面仍按原意图核对，重载后可能无法找回最新记录。摘要不能重建完整模拟，也不能防止有权改写同源存储的程序重建记录。

配置项：api.transaction_submission_enabled、transaction_receipt_journal、transaction_submission_chains、transaction_max_pending，并要求solana_runtime_manifest。签名或视图/账户变化会清空发送资格。状态可能为处理中、已确认、最终确认、失败、过期、未知或回执不符；刷新页面恢复最后签名查询，不自动重签/重发。受控模拟银行不代表可在公网交易或生产资格。

#### 找回 Solana 交易

浏览器丢失最后一笔签名时，管理员可在「交易回执」中展开「找回 Solana 交易」。确认 Router 地址和 Solana 链标识后，点击「查询首页」。列表来自该 Router 的本地提交日志，可能包含其他钱包的记录。请按签名、币种和收款方核对交易。

每页按签名升序显示最多 5 笔。默认列出仍可核对的交易，包括已过期记录。要找回已最终确认、执行失败或回执不符的记录，勾选「含终态交易」后重新查询。查询和翻页只读日志，「刷新本页」会让 Router 向节点复查可更新的交易。单笔复查失败时，该行保留查询前的记录，可选中后单独刷新回执。刷新会改变列表中的待核对项，需要重新遍历时请从首页开始。

最终确认或失败的回执会区分单源记录和双源核对结果。若为旧交易增配了第二个 RPC，可勾选「含终态交易」后查询并刷新本页，为原记录补充见证。若节点缺少回执或两端结果有分歧，先保留原记录，待节点恢复后一并复查。双源核对仅说明两个配置端点返回的执行结果一致，不能证明节点处于不同故障域。

该入口调用 [Solana 交易查询接口](../dex-router/README.md#重启后找回-solana-交易)，不会请求钱包签名或广播。可用 `node test/receipt-history-browser.mjs` 运行本地浏览器测试。联调脚本 `node test/native-economics-browser.mjs` 还会在受控交易执行后清除会话内的签名记录，从 Router 日志找回原交易并核对收付与费用。

复验：`make -C ../integration wallet-lifecycle-current-check`，测试钱包和loopback RPC只在显式联调harness启用；未保存用户私钥，必要代码之外的银行/运行时/日志仍不提交。


实时RPC快照独立模拟（阶段66）：可在固定SBF runtime manifest中设置`rpc_capture: true`并使用空`banks: []`，无需为每个钱包预装账户银行。Router在执行准备同次账户批读中保留完整快照，对外只返回摘要；独立模拟使用该快照并与当前报价/准备哈希绑定。界面标注“RPC账户快照，非历史银行证明”，不将RPC读取当作生产资格。

复验：`make -C ../integration rpc-capture-current-check`。测试manifest生成工具会产生`rpc-capture.json`；原固定银行模式仍保持兼容。


PumpSwap经典/boost（阶段67）：已有经典SPL用户账户且caller/recipient为声明user时，可准备ExactIn/ExactOut、下载单签名交易、原SBF独立模拟及钱包确认发送。卖出目标可能产生额外到账，例如目标1000/实际48185，最低到账与实际收款、5000网络费分别展示；回执保留真实额外到账。自动建户、SOL包装/解包和其他Token版本仍未开放。

复验：`make -C ../integration pump-amm-preparation-current-check`。数据生成`integration/tools/ci/pump-amm-execution-bank.py`复用已保留固定程序；完整闭包约15MiB而单批/快照/模拟输入限制16MiB，总账户缓存预算仍32MiB，生成银行及大程序文件不提交。


Pump原生SOL曲线（阶段68）：固定经典SPL版本、已有Token账户、声明user作为caller/recipient/payer，提供sell、buy、buy_exact_sol_in的ExactIn/ExactOut准备、单签名交易和独立模拟/钱包链路。原生资产使用native:solana:sol，输入或输出账户默认该user；Token侧仍默认ATA。交易金额和网络费分开结算，SOL余额净变动另列，例如实际收到10971且费用5000时净增5971。

能力模型/5新增nativeSolTrading以描述原生SOL交易；nativeFunding仍表示SOL/WSOL自动资金转换，此曲线不开放包装/解包或自动建户。复验make -C ../integration pump-curve-preparation-current-check；毕业迁移指令、其他Token/volume版本和其他链模板仍需独立完成。


Pump经典曲线收款ATA（阶段69）：买入时可显式勾选缺失ATA创建，将幂等创建和兑换放入同一单签名交易；目标地址已存在空System账户并预存SOL时，按实际已有余额只补足租金。Token卖出收原生SOL不开放ATA选项。准备结果分列交易金额、租金最小值、已有预存余额、本次补足额和5000网络费，回执另列用户实际SOL净变动；失败会原子回滚新账户。

能力模型/6只对明确经典曲线模板扩展收款ATA，自动SOL/WSOL转换和毕业迁移仍未接入。复验make -C ../integration pump-native-ata-current-check；九个银行由同一生成工具恢复，生成银行、程序二进制、依赖和临时回执不提交。


PumpSwap classic/boost账户与SOL资金（阶段70）：单池单路报价支持显式创建缺失收款ATA、从SOL补足WSOL输入差额、使用本次新建临时WSOL账户退回未使用的输入资金或将输出解包为SOL。只有兑换方向为WSOL且当前实际路由具备nativeFunding能力时开放包装/解包选项；临时账户只在本次创建并关闭，不关闭已有用户账户。空System规范ATA的预存SOL先用于租金，超过租金的部分在WSOL初始化后成为已有余额，不能冒充本次成交。界面分别显示预存余额、租金补差、包装额、退租、网络费和用户SOL净变动。

能力模型/7为两个已实现PumpSwap模板开放账户和资金选项；其他Token/volume版本、毕业迁移指令及其余链/DEX模板仍按各自能力标签披露。回执从真实pre/post balances和Token余额推导实际新增租金与初始WSOL，准备阶段的估算不替代实际成交归因。复验make -C ../integration pump-amm-funding-current-check；生成银行、独立运行时、二进制、临时签名/回执和截图均不提交。


Orca ExactOut（阶段71，能力模型/8）：已有静态、奖励、自适应、自适应奖励和混合动态数组五个经典SPL模型现支持精确输出目标。前端可选择双向币种，按当前QuoteView计算目标到账所需输入并显示路由；600个固定原始manager场景、连续状态和双池份额网格用于对照。阶段71时这五个模型仅开放报价；阶段81已接入其中静态/奖励两类的经典SPL执行链路，完整验收状态以根进度文档为准，自适应组合仍仅报价。编辑账户字段不能绕过程序/账户身份与独立模拟。原始native manager参考与SBF/CPI交易验证分别记录。复验make -C ../integration orca-exact-out-current-check；需要恢复生成数据时先运行orca-exact-out-reference，生成物和下载依赖不提交。


回执显示交易币对与原报价ID，并按Router地址恢复：切换Router时清除页面上的旧回执与旧签名状态，保留原地址的本地历史；返回原Router后按已保存签名查询，继续显示实际确认状态。回执请求带查询版本，跨Router往返后的旧响应或错误不会覆盖当前结果。用户确认发送后先保存已签名交易的签名，因此发送响应晚于Router切换时仍可回原地址恢复，恢复只查询而不重发。


Raydium CLMM ExactOut（阶段72，能力模型/9）：固定6d7a0f82的静态、奖励、协议Token选费、Bitmap、Custom Seed和动态费六类经典SPL模型支持双向目标输出报价。输入/输出币种收费按原始分支分别舍入，显示目标到账与所需原始输入；947个成功/319个拒绝参考场景、280个单步向量及12组双池份额网格用于对照。这里的Token选费不代表Token2022转账扩展。当前六模型仍只开放报价，交易准备/SBF/钱包能力继续保持未实现标签。复验make -C ../integration rayclmm-exact-out-current-check，生成数据恢复入口rayclmm-exact-out-reference。


标准V3 ExactOut（阶段73，能力模型/10）：Uniswap V3及明确无LM的Pancake V3经典ERC20模型可选择双向币种和精确输出目标。原始Pool合约经真实mint/回调验证单池、同factory简单两跳和双费率池网格，报价字段仍表示原始输入，费用后净链成本未实现时继续明确为空。基础模型仅有定价状态投影，原程序费用/Oracle与钱包余额另作参考观察；这些不授予生产unsigned/钱包执行能力。Slipstream和Pancake LM继续使用各自上下文模型。复验make -C ../integration v3-exact-out-current-check，恢复入口v3-exact-out-reference。

不可变 Balancer Weighted 的双向 ExactOut 前端回归入口：

```bash
make -C ../integration weighted-exact-out-current-check
```

在仓库根目录运行时使用 `make -C integration weighted-exact-out-current-check`。
该入口使用实际 Router HTTP、原始 GIVEN_OUT 回调参考及 Chrome，覆盖多资产池的非首币对和执行能力门禁。原始回调 facade 的证明边界及依赖准备见 `integration/tools/reference/weighted-exact-out/README.md`；开发完成情况以根进度文档为准。

标准 Balancer Stable2 的双向 ExactOut 联验：在仓库根目录执行 `make -C integration stable-exact-out-current-check`，包含原始StableMath目标求解、真实Router HTTP与Chrome显示/执行门禁。参考边界见 `integration/tools/reference/stable-exact-out/README.md`，开发结果只记录于根进度文档。

静态零hook Uniswap V4/Infinity CL 的双向目标报价回归入口为仓库根目录的 `make -C integration singleton-exact-out-current-check`，覆盖实际Router HTTP与Chrome金额/门禁；原核心seed参考及执行边界见 `integration/tools/reference/singleton-exact-out/README.md`。

静态 Infinity Bin 完整树 ExactOut 的真实HTTP/Chrome入口为仓库根目录 `make -C integration infinity-bin-exact-out-current-check`；包含真实原burn的active尘埃、跨bin目标与执行门禁，参考边界见 `integration/tools/reference/infinity-bin-exact-out/README.md`。

Managed Snapshot实际权重的目标报价与Chrome联验入口为仓库根目录 `make -C integration managed-snapshot-exact-out-current-check`，原回调参考边界见 `integration/tools/reference/managed-snapshot-exact-out/README.md`。

Composable普通币对ExactOut的真实HTTP/Chrome入口为仓库根目录 `make -C integration composable-exact-out-current-check`，保持BPT现金但拒绝BPT报价；参考边界见 `integration/tools/reference/composable-exact-out/README.md`。

Raydium经典SPL的ATA创建、WSOL补足/临时退款/解包及钱包／回执联验入口为仓库根目录 `make -C integration raydium-funding-current-check`。独立模拟复用同次RPC捕获，用户签名和提交确认仍分开，开发结果见根进度文档阶段80。


Orca经典SPL执行联调（阶段81）：静态/奖励模型接入单池ExactIn/ExactOut准备、显式ATA/WSOL资金选项、同捕获独立SBF和钱包回执。固定/动态tick数组及原生1/2/3数组窗口使用相同程序边界，捕获的Vault SOL捐赠保持原值；前端分别显示实际收付款、费用和租金。原quote-only参考银行即便协议能力已接入，也不能借用其他池的账户产生unsigned交易。复验入口为仓库根目录 `make -C integration orca-execution-current-check`，实际完成状态仅见根进度文档。

Orca自适应经典SPL执行（阶段82，能力代码/19）：三个既有自适应模型接入初始化Oracle完整字节核对和写权限，并复用单池ExactIn/ExactOut、ATA/WSOL资金、同次捕获模拟和钱包回执流程。初始化Oracle不能按静态空Oracle处理；Token2022和其他版本仍按独立能力边界拒绝。复验入口为仓库根目录 `make -C integration orca-adaptive-execution-current-check`；本批完成与限定范围以根进度文档为准。

Raydium CLMM经典SPL执行（阶段83，能力代码/20）：静态、奖励、Token-fee模型接入单池ExactIn/ExactOut准备、显式ATA/WSOL资金、同捕获原SBF与钱包回执；协议Token收费方向不等于Token2022资产转账扩展。初始化Observation、完整数组及原Memo/附属Token2022程序身份均纳入验证；Bitmap、Custom Seed、动态费和其他版本仍需各自执行适配。复验入口为仓库根目录 `make -C integration rayclmm-execution-current-check`；实际验收状态只见根进度文档。

Raydium已声明扩展模型执行（阶段84，能力代码/21）：Bitmap、自定义seed和动态费的完整状态接入经典SPL原swap_v2、显式ATA/WSOL、同次捕获模拟及钱包流程。45场景181项浏览器检查覆盖三个模型各三种收费模式，并核对扩展在剩余账户首位、可写且绑定当前池。复验入口为仓库根目录 `make -C integration rayclmm-advanced-execution-current-check`；本批33项冻结检查、162份API/162份回执/324次原交易及667项Chrome已通过本地限定验收，完整范围见根进度文档。

EVM固定块准备（阶段88）：仅当链配置明确公布`execution.evmPreparation`时，页面提供Gas上限、最高Gas单价、优先费和网络费预算（wei），调用`POST /v1/quotes/{id}/prepare-evm`并下载完整待签名JSON。改变费用会撤销此前准备。此接口自行读取固定块RPC身份/状态/资金与pending nonce；来源级别为RPC观察，独立EVM执行及链特定费用尚未闭合。页面不使用Solana Wallet Standard签署EVM交易；核心服务不持钥、不签名、不广播。

### 查询 BSC 单池回执

管理员在「交易回执」中展开「查询 BSC · Pancake V3 单池回执」，填写小写交易哈希并点击「查询回执」。当前 Router 已核验过 Pancake V3 交易签名时，也可点击「带入最近核签哈希」。查询只需要哈希，报价过期后仍可使用。刷新页面后可以从外部钱包复制哈希再次查询。

「未观察到」表示当前节点尚未查到该交易。核签本身不会广播交易。处理中或暂时查不到时，请核对钱包中的发送状态和网络，稍后用同一哈希复查。成交金额来自节点报告的池兑换和代币转账事件。回滚时仍可能产生网络费。单次查询不能证明最终性。支持范围见 [Router 回执接口](../dex-router/README.md#查询-bsc-pancake-v3-单池回执)。

需要复核实际收付时，勾选「核对余额和授权」后重新查询。节点须支持按区块哈希读取历史状态，以及按交易序号执行 `debug_traceCall` 的 `prestateTracer` 和 `callTracer`。已打包的交易会核对付款人、收款人、池和 Router 的余额变化、授权和网络费。回滚时仍可看到付款人的网络费支出。处理中和未观察到的交易没有余额结果。

勾选后如果节点不支持追踪或余额与回执不一致，页面不会把事件结果标成余额核对通过。取消勾选可单独查询事件。

Router 配置第二个 BSC 节点后，可勾选「双节点复核」。如果同时勾选余额核对，两端都要支持追踪，收付和授权也必须一致。再勾选「检查 finalized 覆盖」，可查看两个节点共同确认到的较低高度、区块哈希和交易块覆盖情况。若尚未覆盖，稍后重查。成交或回滚描述执行结果，两者都可能尚未覆盖。

覆盖检查只适用于近期交易，所需父链跨度最多 32 块。历史交易可关闭覆盖检查，保留双节点复核。双节点结果仍是节点报告，无法单独证明主网最终性。

### 找回 BSC 跟踪记录

Router 已配置[交易日志](../dex-router/README.md#保存和找回-bsc-回执)时，勾选「保存到 Router 跟踪日志」再查询，可让其他管理员或重启后的同一 Router 找回交易。默认不保存。保存的是这次核对的记录，不会启动后台轮询，也不会发送交易。

1. 点击「读取跟踪首页」，需要时点击「下一页」。每页最多 4 条，显示上次保存的状态。读取列表不访问链上节点。
2. 点击「带入复查」，将交易哈希和已保存的核对选项带回表单。此时默认只读。核对所连 Router、交易哈希和选项后，点击「查询回执」获取当前节点结果。
3. 如需更新日志，保留原有核对项并勾选保存，点击「查询并保存」。可以增加核对项。若只想查看事件，取消保存后再调整选项。其他管理员可能已更新记录，发生冲突时请重新读取首页。

离开页面或切换连接会清除当前显示。取消请求不能撤销服务端已经完成的保存，状态不明时可重新读取列表。

### 核验已准备的 EVM 交易签名

配置了固定块准备的 Router02 或 Pancake V3 路径通过账户检查后，下载待签名交易并交给外部钱包复核。交易仍在有效期内时，在「交易回执」中展开「核验已准备的 EVM 交易签名」，填入钱包返回的交易哈希和完整的 type 2 已签名交易，均为带 `0x` 前缀的小写十六进制。核对付款人、网络、收付、费用和 Router 地址，再勾选确认并点击「仅核验签名」。

任何取得交易原文的人都可能广播它。请只向自己信任的 Router 提交核签请求，使用 HTTPS 或本机回环地址。页面先核对交易模板和哈希，随后由 [Router 核签接口](../dex-router/crates/execution-preparation/README.md#verify-an-externally-signed-evm-preparation)恢复签名人。核签成功仅说明签名人与已准备交易一致。默认不登记，核签不会广播或重新检查实时余额和授权。更换报价或准备交易后，须按最新内容重新核对。

若 BSC 模拟模式要求核对下一块或自动补齐存储槽，手动核签前也须完成独立本地模拟。提交时页面先将模拟摘要发给 Router 复查，复查通过后才发送签名原文。核签回执和可选登记记录须带回同一摘要。手动核签不会连接钱包节点，仍需自行核实链上状态、余额及授权。

如需在刷新页面或 Router 重启后找回 BSC Pancake V3 的原报价，在核签前勾选「核签后登记 BSC 交易哈希和报价条款」，重新确认并点击「核签并登记」。Router 须已配置交易日志。其他管理员也能查看交易哈希、报价和签名条款。登记不保存签名交易原文。

登记后可[读取跟踪首页](#找回-bsc-跟踪记录)。仅登记的交易尚无节点观察。点击「带入复查」后，页面按登记时的条款核对节点返回的交易，并将原报价与实际收付分开显示。若登记时连接中断，请先在列表中核实是否已写入。

#### 使用 Router02 浏览器钱包

先准备交易并通过「独立本地模拟」，再展开「核验已准备的 EVM 交易签名」。检查 Router 地址、网络、付款人和收款人、交易限额、费用及期限。只有信任当前页面及 Router 时才勾选本次授权。点击钱包签名按钮后，在钱包中核对账户和交易内容。

页面要求钱包支持 `eth_signTransaction`。在签名前和钱包返回后，页面均会向钱包节点复查。页面在本地核对 type 2 交易字段与哈希，再交由 Router 核验签名人。钱包不支持仅签名时，页面不会改用发送交易的方法。

核签通过后，可在报价有效期内下载一次已签名交易原文。请先核对交易哈希，妥善保管文件。页面不登记、不广播这笔交易。一次性下载只限制本页面的取回次数，清空页面无法撤销签名，也不能阻止已取得文件的人提交交易。

#### 使用 BSC 浏览器钱包

BSC Pancake V3 单池交易准备就绪后，如果 Router 已配置与报价区块匹配的本地执行状态，可先点击独立模拟。页面会核对待签交易摘要、模拟回执、实际扣款、收款人到账和本地费用。精确输出的未用额度按待签交易输入上限减去实际扣款计算。该上限可能比你在报价时填写的最高卖出量更低。本地模拟不会签名、广播或确认链上结算。

「BSC 模拟状态」默认仅使用本地状态。选择「核对账户和存储证明」后，Router 按准备时读取的状态根核对本地账户和存储值。选择「核对证明和报价区块头」还会重算区块头哈希并与报价比对。哈希一致不能证明主网共识或最终性。

若模板中的账户值已过期，选择「核对证明和区块头，刷新状态」。Router 使用经证明的余额、nonce 和存储值执行本次模拟，保留报价区块、模板地址、合约代码和存储槽范围。刷新不会修改原模板或改用最新区块。

若模板区块不同，但合约与读取范围仍适用，Router 支持时可选择「按报价区块和下一块刷新执行环境与状态」。Router 核对报价区块与下一块的区块头，并按报价区块的证明刷新状态。页面核对父块哈希、高度、时间、费用和出块地址。下一块尚不可用时模拟会失败。模拟只将区块字段投影到上海规则下执行，无法证明 BSC 实际分叉执行或链上结算。

若模板缺少存储槽，选择「刷新执行环境与状态，自动补齐存储槽」。若模板只配置了合约代码，页面仅开放此模式。该模式也会刷新区块，使用本地上海规则。Router 将节点的访问列表仅用作提示，结合合约存储布局确定读取范围，再按报价区块的状态根验证每个存储值。节点须支持 `eth_createAccessList`。页面显示新增并验证的存储槽数量。

当模板的账户列表为空时，页面仅开放「使用交易准备时核验的合约代码，自动补齐存储槽」。页面按报价区块哈希核对 Router、工厂、池和两种代币的代码摘要，并检查模拟证据是否绑定本次交易准备。缺少任一合约代码或绑定不符时，模拟结果不能通过核对。

选择模式后点击「独立本地模拟」。页面核对 Router 报告的验证范围、报价区块和状态根，展示账户和存储槽数量。节点缺少历史状态、证明不符或缺少所选模式的结果时，本次模拟失败。切换模式后需重新模拟。

BSC Pancake V3 单池交易准备完成后，可以使用支持 `eth_signTransaction` 的浏览器钱包。钱包签名和手工导入都会在页面内核对签名人与交易准备中的付款人。请在安全页面操作，只向可信 Router 发送签名原文。任何持有原文的人都可能广播交易。

当页面选中「按报价区块和下一块刷新执行环境与状态」或自动补槽时，浏览器钱包签名前须先运行独立本地模拟。此规则也适用于默认选中自动补槽的无文件配置。页面核对模拟摘要，钱包节点在预检前后核对下一块的区块哈希、父块、时间、出块地址、Gas 上限、基础费和混合哈希。预检通过后，页面仅携带模拟摘要向当前 Router 复查准备实例，再请求钱包签名。钱包返回后，页面再次读取下一块并复查 Router 摘要。若准备已替换、区块变化或复查失败，页面不会提交签名原文，请重新取价。切换模式或重试模拟会清除钱包确认。

1. 在「核验已准备的 EVM 交易签名」中点击「连接 BSC 钱包」。钱包网络须为 BSC，所选账户须为报价中的付款人。
2. 核对收款人、币种、限额、费用和 Router 地址。需要保留原报价时勾选登记。确认同意将签名原文交给该 Router 核签，再点击「钱包签名并核签」或「钱包签名、核签并登记」。
3. 页面会先通过钱包节点检查报价区块和最新区块，复核合约代码、付款人余额、授权、交易计数及交易模拟返回值。复查通过后，请在钱包中再次核对并批准签名。所有复查通过后，页面将签名交易交给 Router 核验，不会替你广播。需要独立模拟的模式会同时提交 `simulationReviewHash`，并核对核签响应和可选登记记录中的摘要。登记后，在跟踪列表和回执中可以复查该摘要。
4. 核签成功后，可以在「查询 BSC · Pancake V3 单池回执」中带入最近核签哈希。未广播的交易通常查不到回执。登记也不会触发广播。

**可选广播默认关闭。** [静态部署白名单](src/pancake-policy.js) 为空。部署方审核 BSC 执行器后，可按链标识 `chainKey`、执行器地址 `target` 和运行时代码摘要 `codeSha256` 添加记录。页面还会核对准备实例、池和工厂。仅当使用浏览器钱包、通过刷新执行环境或自动补槽模式的独立模拟复查、核签并登记成功时，获准的部署才显示广播选项。手工导入的签名无法在这里广播。

再次核对交易哈希、收款人、限额和费用，确认没有通过其他渠道提交后，单独勾选风险确认并点击「广播已登记的真实交易」。页面会重新预检和复查模拟摘要，随后向钱包节点提交一次。广播涉及真实资金，即使执行失败也可能扣费。取消、切换模式、断开钱包、报价过期或结束提交都会清除页面保留的签名原文。停止等待无法撤回已发出的请求。

浏览器本地保存核账信息，不保存签名原文。刷新后可在 BSC 回执区点击提交记录，核对带入的原交易哈希和当前 Router 后查询。节点接收不代表成交。若状态为 `UNKNOWN` 或提交中断，请按原哈希复查，勿重发。

钱包需要支持按区块哈希读取状态，包括 `eth_getStorageAt`。钱包节点的最新区块上，工厂正反两个方向查询到的池须与报价一致。当前仅支持未启用流动性挖矿合约的池，`lmPool()` 与对应存储槽都须为零。节点无法按哈希查询、报价过期或模拟金额已变化时，请检查节点并重新取价。钱包不支持仅签名时，可使用上面的手动核签流程。钱包节点复查仍依赖节点报告，不能证明独立执行或交易最终性。

从仓库根目录运行[已签名交易 VM 专项](../dex-router/crates/execution-preparation/README.md#signed-pancake-v3-execution-in-a-local-vm)，可在同一个本地 EVM 中复验钱包预检和交易结算。测试钱包核对签名请求后，返回 Rust 本轮生成且已由 Router 核验的一次性签名。仅测试程序在隔离虚拟机中提交交易。创世块和报价锚点使用受控数据，按哈希读状态由测试适配器转换为本地块高，无法据此判断主网节点对 EIP-1898 的支持。

如需在另一个进程复验钱包和浏览器，先设置 `export XONE_PANCAKE_BROWSER_FIXTURE=1`，再按上述 VM 专项的工作进程命令设置 `XONE_PANCAKE_WORKER` 并重新导出样本。该选项仅用于隔离环境，使用公开可复现的测试账户，切勿向该账户转入真实资产。默认随机账户无法在进程结束后再次签名。保留该终端的 `XONE_PANCAKE_PREP_DIR` 环境变量，运行以下检查。浏览器检查需要 Playwright 和 Chrome。

```sh
node frontend/test/pancake-wallet.mjs
node frontend/test/pancake-receipt-browser.mjs
node frontend/test/pancake-proof-browser.mjs
```

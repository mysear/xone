# 区块解析阶段 Kubernetes 部署

本目录为首批八条链生成解析 owner 和下游 Router 的现场候选清单。每条链在两个可用区各放置一个正常 Parser 副本和一个 Router 副本。Parser 使用各自的状态卷，由 PostgreSQL 租约及 Kafka producer fencing 决定规范 writer。Router 使用独立消费身份和临时工作卷。

## 打包同一候选

使用获批的 Linux release 候选构建，其平台与两个可用区中的节点一致。镜像打包使用 [候选构建清单](../../integration/README.md#首批链区块解析窗口) 已固定的三个服务二进制，并从同一 Git 提交取出启动器。清单摘要由独立批准渠道提供。

```sh
python3 deploy/kubernetes/stage_candidate.py \
  --manifest "$XONE_CANDIDATE/manifest.json" \
  --manifest-sha256 "$XONE_APPROVED_MANIFEST_SHA256" \
  --base-image "$XONE_APPROVED_BOOKWORM_BASE" \
  --output "$XONE_IMAGE_CONTEXTS"
```

输出的 `contexts.json` 记录源提交、清单摘要、平台、启动器、各二进制摘要和 ELF 动态加载器。用 Docker BuildKit 在输出记录的平台分别构建三个上下文，`--platform` 使用报告中的值。镜像构建再次核对可执行文件和启动器摘要，由镜像内的加载器解析动态依赖，并在 `/usr/share/xone/runtime-packages.tsv` 留存实际系统包版本。使用批准的镜像发布流程取得最终镜像摘要，再写入部署计划。现场流程使用同一份候选清单做运行进程和文件摘要比对。

## 生成清单

```sh
python3 deploy/kubernetes/render.py --plan "$XONE_DEPLOYMENT_PLAN" > xone-stage1.json
```

计划使用 JSON，字段如下。

| 字段 | 值 |
|---|---|
| `version` | 整数 `1` |
| `namespace`、`cluster_domain` | 已批准的命名空间与实际集群 DNS 域 |
| `zones` | 两个不同的 `topology.kubernetes.io/zone` 标签值，按副本 a、b 排列 |
| `storage_class`、`parser_storage` | 已存在的 Parser 存储类与每副本容量，例如 `100Gi` |
| `images` | 以 `chain-parser-go`、`chain-parser-rust`、`dex-router` 为键，值为含 `@sha256:` 摘要的发布镜像。三种镜像使用同一候选清单固定的可执行文件 |
| `resources` | 同一组镜像键。每个值包含 `requests` 与 `limits`，各含 `cpu`、`memory`、`ephemeral-storage`，例如 `500m`、`2Gi`、`2Gi` |
| `chains` | `ethereum`、`base`、`bsc`、`solana`、`arbitrum`、`optimism`、`polygon`、`avalanche`。每条链提供 `parser` 和 `router` 两个 Secret 名称数组，均按副本 a、b 排列，所有名称唯一。Solana 另需 `bank_exchange`，其 `primary` 和 `backup` 各指向一个不同的现有 PVC |

渲染使用 [首批链配置](../../integration/config/chain-targets.json) 核对 owner。输出包括 32 个 StatefulSet、32 个 Service 和 16 个 PDB。现场预先提供 Kubernetes 1.31 或以上、命名空间、镜像访问、每副本 Secret、Kafka、PG、来源、归档与监控。状态存储类使用 `WaitForFirstConsumer`，容量和可用区须满足两个 Parser 副本独立放置。Solana 的两个交换卷分别给同节点的主、备 Yellowstone Bank exporter 使用，同时须支持跨区并发读写，并在获批单区故障时依然能由存活区挂载。两份交换卷均为 Pod 启动依赖。现场应核对 CSI 拓扑、ReadWriteMany、UID/GID 65532 写权限和故障域。 [Kubernetes StorageClass](https://kubernetes.io/docs/concepts/storage/storage-classes/)

## 实例配置

以对应服务的 `config/config-prod.yaml` 为结构参考，给每个 Secret 提供一份只含本工作负载目标链的 `config.yaml`。同一链的四份配置采用同一链指纹、owner、配置版本、Kafka 集群和该链的真实 journal topic。配置使用 `service.role=online`，`state.path=/var/lib/xone`。服务启动前将配置内的链键、owner 和创世指纹与工作负载声明比较，拒绝误配的 Secret 和多链配置。Go Parser、Rust Parser 和 Router 的状态引擎分别为 Pebble、RocksDB 和 memory。对外部来源、Kafka、PG、归档及 API 采用批准的 TLS 和访问策略。配置引用的所有随 Secret 交付的文件均使用 `/run/secrets/` 下的绝对路径。

- 每个副本用 `@XONE_POD_NAME@` 作为 `journal.kafka.replica_id`，用 `@XONE_INSTANCE_ID@` 作为 `control.instance_id`。前者展开为稳定 Pod 名，后者加入当前 Pod UID。
- Go Parser 主 API 监听 `0.0.0.0:8091`，Rust Parser 监听 `0.0.0.0:8092`。StateControl 使用 `@XONE_POD_IP@:8191` 或 `@XONE_POD_IP@:8192`，集群须提供服务原生校验认可的私有 Pod IP，探针使用 IPv4 loopback。每个副本的独立服务证书须覆盖其 Pod DNS。Secret 另需 `health-ca.pem`、`health-client.pem` 与 `health-client.key`，供探针验证服务证书和呈交受信客户端身份。
- Parser 使用 `control.backend=postgres`，Secret 提供 `control-db-dsn`，其中的 TLS 路径使用绝对路径。配置的 `control.dsn_file` 指向启动器复制的 `/run/xone-config/runtime/control-db-dsn`。启动器以 `0400` 保存副本，展开实例字段后运行服务自身的 `--check-config`，再启动业务进程。
- Router 主 API 监听 `0.0.0.0:8080`，使用 `control.backend=disabled`。其 `journal.source_urls` 指向两份 Parser Pod DNS 的 HTTPS 主 API，`journal.state_control_sources` 以对应主 API URL 为键，值为同 Pod 的私有 StateControl HTTPS URL，同时提供 `journal.source_tls`。Pod DNS 格式为 `xone-<chain>-parser-<a|b>-0.xone-<chain>-parser-nodes.<namespace>.svc.<cluster_domain>`。
- Rust Parser 的 Solana 主来源使用 `/run/xone-bank/primary` 作为 `manifest_directory`，备用来源使用 `/run/xone-bank/backup`。每个来源仍需绑定实际同节点 Yellowstone、冻结 Bank 和独立 finalized 见证。 [来源配置与原件](../../chain-parser-rust/docs/normal-yellowstone-recovery.md)

启用 Solana 共享卷自动回收时，两套 Parser 的 `yellowstone.<chain>.shared_reclamation` 均设为 `true`。两个交换卷以共同 GID 65532 提供组读写权限，根目录设 setgid，Agave 导出器加入同组。每个导出器在自己的节点及网络命名空间运行引用桥，经 mTLS 和 bearer 直连两个有独立证书和副本身份的 Parser Pod DNS。发布前验证交换卷在两个可用区和导出节点之间对同一文件提供一致的共享及排他锁。 [引用桥配置与验证](../solana/README.md)

使用交换卷锁取证工具的部署可在每份现有 PVC 挂载根下预置 `manifests/` 和 `probes/` 两个兄弟目录，两者均使用批准的交换 GID、组读写遍历权限与 setgid。两个 Parser 的主、备 `manifest_directory` 分别指向 `/run/xone-bank/primary/manifests` 和 `/run/xone-bank/backup/manifests`。相应 Agave 导出器的 `XONE_BANK_SOURCE_CONFIG` 也将 `manifest_directory` 指向其挂载视图中的同一个 `manifests/`，探针计划使用同卷 `probes/`。渲染的挂载根和现有部署默认布局保持原样。已在挂载根存放原件的部署，只在获批的迁移窗口协同变更双方配置并验证保留的原件与锁 inode。

同一 PVC 的三个参与方可以使用不同的绝对挂载点，但清单目录和探针目录相对卷根的路径须分别一致。核对每个辅助容器的清单和探针目录，以及 Parser 和 Agave 业务容器的清单目录。不要用其他卷覆盖这些路径或其内部文件，尤其是 `manifests/.xone-retention-locks/`。否则探针与业务进程可能在不同文件系统上加锁。

使用固定到相应 Parser 或 Agave 节点、具备相同 UID/GID 与同一 PVC 挂载视图的获批辅助 Pod 运行 peer。辅助 Pod 提供 Python 和取证脚本，也可从相同节点的受控 SSH 入口运行。 [共享卷锁取证命令与计划格式](../solana/README.md#共享卷锁取证)

## 现场复核

同链 headless Service 为两个有稳定名称的 Pod 提供 DNS，包括温备。普通 ClusterIP Service 的业务端点由 readiness 控制。Parser 健康探针验证 mTLS，启动和存活探针读取 `/health/live`，就绪探针读取 `/health/ready`。Router 使用集群内 HTTP 检查这两个路由。

StatefulSet 采用 `OnDelete`。主动更换应先复核备主水位和接管条件，逐个替换并核对租约、Kafka 及 Router 实际消费。PDB 对驱逐保留一个就绪实例，允许驱逐已不健康的 Pod。通过直接删除或控制器操作替换 Pod 时，单独执行上述顺序和复核。 [Kubernetes StatefulSet](https://kubernetes.io/docs/concepts/workloads/controllers/statefulset/) · [Kubernetes PDB](https://kubernetes.io/docs/concepts/workloads/pods/disruptions/)

固定候选镜像摘要，保留现场准入、实际 Pod 选区、持久卷身份、进程、租约、发布回执和跨区故障演练原件。使用 [解析现场验收入口](../../integration/README.md#解析阶段统一验收) 复核恢复、八链同窗 SLO 和 Router 交付。

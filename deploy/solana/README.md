# Solana Bank 共享卷留存

两个 Rust Parser 副本读取同一对交换卷。每个来源使用单独的卷和唯一 Agave 导出器。在两个 Parser 上配置相同来源 ID、创世指纹和 owner assignment，并设 `yellowstone.<chain>.shared_reclamation` 为 `true`。保留两个副本独立的 `journal.kafka.replica_id` 和 `control.instance_id`。两副本的私有 API 都启用 mTLS 和 bearer。

在各导出器的 `XONE_BANK_SOURCE_CONFIG` JSON 中设 `shared_reclamation` 为 `true`，将 `refs_endpoint` 设为同网络命名空间的 `http://127.0.0.1:8093/source-refs`，`refs_token_file` 指向只供导出器和桥读取的绝对凭据路径。同一网络命名空间的不同导出器各自使用一个端口。导出器 `source_id` 应属于下述两个来源。

引用桥政策 JSON 使用 `version: 1`、`owner_assignment_version`、`native_source_ids`（两个来源 ID）和 `consumers`（两个副本）。每个副本填 `host`、`port`、`replica_id`、`ca_file`、`cert_file`、`key_file` 和 `token_file`。证书和令牌路径可相对于政策文件。`host` 使用与证书 SAN 一致且只指向该副本的 DNS 名称。使用包含启动脚本和服务代码的同一发布提交。

```sh
python3 deploy/solana/source_refs_bridge.py \
  --source-config "$XONE_BANK_SOURCE_CONFIG" \
  --consumers /path/to/refs-consumers.json
```

导出器通过共享卷内 `.xone-retention-locks` 的固定锁文件排除仍在读取的会话，在锁内请求桥，并持锁至删除和目录同步结束。两个副本各提供本地持久、归档待交接和暂存保护引用。只有通过 PostgreSQL 当前租约及精确原生提交核验的写者提供水位。桥合并两边的保护集合，并拒绝缺少可信副本、身份冲突、写者不确定和超时的请求。共享选项启用后，旧单副本接口仍提供引用查看，回收授权由桥提供。

两个交换卷的根目录使用三方共同的 GID、组读写及遍历权限，并设 setgid。Kubernetes 渲染的 Parser 使用 GID 65532，Agave 导出器身份也需要这个组。在共享模式下，新发布的 Bank 请求和 manifest 为 `0640`，锁目录为 `02770`，锁文件为 `0660`。启动器仍以 `umask 077` 保护私有配置及凭据。已存在的锁文件保持原 inode，升级时核对其组及权限。

部署时用两个实际 Parser 节点和 Agave 节点验证同一交换卷 inode 的锁互斥。目录预算须容纳活跃会话、WAL 轮换、已提交但尚待归档的原件，并留出断联恢复用量。主备任一不可验证时，导出器在预算内继续导出，达到上限时等待恢复。共享模式只自动处理带 `-gc1` 会话标记的原件，升级前留下的文件沿用已有授权归档及回收流程。

现场确认两个副本均返回可信引用，最新原生 Bank 可连续发布，回收前后两副本的受保护文件均存在。切换写者并独立阻断任一副本，复核水位交接、停删、恢复后的回收和新 Bank 发布。保留交换卷身份、租约、原始文件清单和采样窗口，关联同一候选构建。

## 共享卷锁取证

每份交换卷预留一个与 manifest 目录同挂载的兄弟目录。两个目录由运维方为对应的交换组设置 setgid 和组读写遍历权限。探针仅在预留目录创建唯一的私有子目录和测试锁文件。探针结束时按 inode 检查清理，无需改动活跃 manifest 目录或生产锁文件。使用实际 Parser 及导出器的执行身份和挂载视图。如果用辅助进程启动 peer，需在同节点挂载同一份交换卷，并使用对应用户与组。

从获批拓扑与现场节点分别取得卷身份、节点、可用区及 `/proc/sys/kernel/random/boot_id`。为每个节点准备调用 `python3 /path/to/verify_bank_rwx.py peer` 的受控入口。Kubernetes 可使用固定到对应节点、以相同 UID/GID 挂载同一 PVC 路径并装有 Python 和脚本的获批辅助 Pod。也可用 SSH 在对应节点以相同身份与挂载视图启动。`command` 是完整参数数组，工具直接启动，不拼接 shell 命令。使用 `kubectl exec -i` 或 SSH 时保留 stdin 和 stdout，省略终端分配，并保证 stdout 只承载协议回复。下列示例展示获批辅助 Pod 的一个 actor。

```json
{
  "node": "parser-node-a",
  "zone": "zone-a",
  "boot_id": "11111111-1111-1111-1111-111111111111",
  "uid": 65532,
  "manifest_dir": "/exchange/primary/manifests",
  "probe_dir": "/exchange/primary/probes",
  "command": ["kubectl", "exec", "-i", "xone-bank-probe-a", "--", "python3", "/opt/xone/verify_bank_rwx.py", "peer"]
}
```

计划 JSON 包含 `version: 1`、`scope: site` 和 `volumes`。`volumes` 须各有 `primary`、`backup` 条目，每个条目包含独立的 `volume_id`、交换组 `gid` 与 `actors`，后者须各有 `parser-a`、`parser-b`、`exporter`。两个 Parser 在两份卷上的身份需一致，并分别位于不同节点与可用区。导出器可与某个 Parser 同节点，此时该对子保留为同节点控制。对照获批计划的独立 SHA-256 后执行。

```sh
python3 deploy/solana/verify_bank_rwx.py collect \
  --plan /path/to/approved-bank-volume-probe.json \
  --plan-sha256 "$APPROVED_PLAN_SHA256" \
  --output /path/to/new-bank-volume-probe-report.json
```

工具先读取两份卷的实际目录身份，拒绝同一 Linux 内核看到的主备目录别名，再创建探针。报告保留每对 actor 双向加锁、同进程独立文件描述符控制、锁释放后的排他获取和写入摘要回读。拒绝、超时或清理无法确认时返回失败。报告中的探针路径可用于经运维方确认后清理残留的临时资源。`component` 模式适用于本地夹具。`site` 结果需与独立的挂载、物理节点和可用区记录一起交付，现场还需附故障切换和实际 Bank 回收的原件。

每卷最后一次回读后，三个角色依次通过 `detach` 复核摘要并关闭锁文件，避免 NFS 在删除仍打开的文件时留下 `.nfs*` 条目。创建者保留目录句柄，在 `cleanup` 时复核目录及文件身份、权限、变更时间和链接数。文件被替换或目录身份改变时停止清理。采集器和所有 peer 必须同步升级，旧报告缺少关闭事件时需要重新采集。

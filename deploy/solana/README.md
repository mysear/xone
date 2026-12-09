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

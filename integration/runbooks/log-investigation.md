# 本地故障检索

1. 保留报价响应头 `X-Request-Id`，以及响应中已有的 `quoteId`、`chainKey`、`quoteViewId`、`snapshotRef`、`configRelease` 和 `economicPolicyHash`。不要保存身份凭证、用户地址和原始请求正文。
2. 在 Router 的 JSON 日志用 `request_id` 查该次请求。重复请求即使共用报价，也要分别核对排队和计算耗时。存在 `snapshot_trace_id` 时，用它匹配解析器 `block_pipeline_trace` 事件的 `trace_id`。同一块可能有多个尝试，按 `span_id` 区分，再比对链、块哈希、规范代次、在线代次和日志序号。没有快照的失败请求不能关联到上一块。
3. 认证读取/internal/quotes/{id}/evidence和/internal/chains/{chain}/status；过期证据仍显式显示expired和snapshot_valid。
4. 在owner解析器核对同一chain/generation/journal_seq的baseline_committed；parser状态ready不等于router图ready。
5. STATE_TOO_OLD表示在线年龄超预算；历史gap独立存在不阻断当前scope。不能通过改时间或忽略旧writer使其ready。
6. 查三个服务 `/metrics` 中的 `xone_log_dropped_total` 和 `xone_log_write_errors_total` 增量。缺记录时先核对日志级别、`logging.trace_sample_every`、事件字节上限和队列容量。正常区块默认按哈希约取百分之一，正常报价默认全取。失败与重组绕过采样，仍受级别和写入条件限制。追踪缺失时用已提交的日志、快照和验证证据核对状态，不能仅凭追踪判断有无提交。
7. 源读取不确定或依赖缺失时暂停范围并恢复可信当前基线；生产Kafka/PG/reorg/多区演练尚未接通，不能将本地恢复手册当生产恢复已验收。

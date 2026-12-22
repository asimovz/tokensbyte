# 日志统计 v3：上线与回退

## 隔离验证

仅限断网、一次性的 PostgreSQL 18 空集群。不要在生产执行 tests。创建空库 tb_stats；只对测试会话设置 `PGOPTIONS='-c tb.synthetic_test=on'` 并用 psql -X -v ON_ERROR_STOP=1 依次执行 tests/fixture.sql 与 index-v3.sql（分两次，不能包在同一事务），再执行 VACUUM (ANALYZE) logs。fixture 限定库名、显式开关与空表条件。

按 README 分别构建上一版（release 提交 6733df5 的 production.diff）及当前补丁，分别监听同一隔离网络的 127.0.0.1:39622 和 39623。仅用合成数据与 lab_guard 只读角色。用相同的随机测试字符串作两个实例的 JWT_SECRET 和测试进程的 TB_SYNTHETIC_TEST_KEY（以 synthetic-test-only- 开头，至少 32 字节），禁止使用生产密钥。用 Python 3.10+ 在同一隔离网络运行：

```bash
python3 tests/compare.py 39623
```

比较授权、日期、费用、成功/失败、列表、脱敏、历史消费、跨标签与子区间命中。不可只看 HTTP 200。故障注入另在测试库中用仅对 lab_guard 生效的临时 RLS 读策略，让聚合语句的单次 InitPlan 延迟 3.2 秒、64 秒，检查超时后的活动查询和咨询锁；禁用模拟策略后核对正常恢复。模拟 log-0 从状态 0 补结算为 200，费用增加 1.50、赠送增加 0.25，等缓存过期重新核对。勿在生产模拟故障或修改样例数据。

## 生产发布

1. 检查磁盘、I/O、应用连接余量、长事务、锁等待、并发 DDL 与同名索引。用独立连接以表所有者执行 `psql -X -v ON_ERROR_STOP=1 -f index-v3.sql`，不可用单事务封装，不由应用自动迁移。索引包含分类、状态、金额、赠送；不移除原有索引。并发创建不阻断普通写入，但需要两次扫描、临时空间和 WAL，会增加 I/O 与后续写放大。并发维护工作进程为 0，维护内存 96 MB；持续观察 I/O、响应延迟及网关错误。
2. 观察 pg_stat_progress_create_index，完成后核实定义及有效性。若已存在且正确，不重复执行；同名定义不同或无效应停止并另行评估，绝不盲删重建。

```sql
SELECT phase, blocks_done, blocks_total, lockers_total, lockers_done
FROM pg_stat_progress_create_index WHERE relid='public.logs'::regclass;
SELECT indisready, indisvalid, pg_size_pretty(pg_relation_size(indexrelid)),
       pg_get_indexdef(indexrelid)
FROM pg_index WHERE indexrelid=to_regclass('public.idx_logs_report_time_v3');
```

3. 核对制品 SHA-256，一次一台在空闲的 39623 端口启动 v3，保持旧版运行。使用只读根目录、非 root、0.75 CPU、192 MiB、禁提权、仅回环监听；检查 /api/health 为 OK、两个接口匿名均 401、无业务转发路由。核实 Nginx 读取超时大于 60 秒并覆盖鉴权和列表开销。
4. 备份站点配置；只把上述两条精确 location 的 proxy_pass 从 39622 改至 39623，将 X-Stats-Guard 从 v2 改为 v3。原子替换、nginx -t 后优雅 reload。确认主容器和 Nginx 主进程未变、HTTPS 401 响应带 v3、主站健康 200、无新增网关异常，才继续下一台。避免强停旧连接。监控统计服务的 report served（source、cached）、report unavailable、report time budget reached、log list query failed 和数据库等待。
5. 回退：逐台确认 v2 仍健康并核对切换后配置未被他人修改，恢复上述两个端口及标识，验证配置后优雅重载，确认响应头和主站健康。保留新旧实例排空。索引与旧版兼容，无需回退数据库、删除索引、重启主应用或数据库。

## 2026-12-22 验收记录（UTC+8）

- PG18.4 隔离库 103,684 条合成记录，单日 8,642 行，简化小时分类 SQL 对比 7 次，中位数 12.128 → 10.783 ms，shared hit 292 → 67，建后 Heap Fetches 0。不能据此推算生产提速比例。
- 新旧接口 81 组条件对照、用户隔离、管理员和下级权限、脱敏、费用及批量消费通过；日、小时、日+小时子区间均命中同一 as_of，非整点裁剪单独生成。注入慢查询后 3.39 秒可成功、60.09 秒正常降级并返回明细，随后活动统计和咨询锁均为 0。过期重算与原表一致，补结算成功数 +1、失败数 -1，总数不变。
- 正式库在线创建索引 1,350 MB，ready/valid 均为真。对当日 [00:00, 08:24:26) 的单次限时只读 EXPLAIN ANALYZE：Index Only Scan，131,891 行 → 17 个小时分类组，Heap Fetches 57,985，执行 384.902 ms。新写入数据仍可能回表。不是端到端延迟或吞吐承诺。
- 三个节点逐台切换；主应用未重启，旧统计服务保持运行，HTTPS 鉴权与健康探测通过。没有用生产用户身份构造测试请求。制品 SHA-256：`02c3e8b34d93b31d83e35e9f851fefa5362ddfbc20bc1c33d1f69573f23f7958`。
- 上线观察：批量报表一次耗时 4.66 秒的 SQL 成功返回；一条带用户条件的日志请求在 1.691 秒被客户端断开（499），同一来源同目标的另一组筛选请求同秒返回 200。两条 SQLx WARN 为超过 1 秒的慢查询提示，不是 60 秒超时报错。此时尚无常规管理员跨标签的生产命中率样本。

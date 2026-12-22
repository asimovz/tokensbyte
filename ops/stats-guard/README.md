# 独立只读统计服务

`production.diff` 与固定基线一起还原统计服务源码。**仅在独立导出的目录应用，不可覆盖主服务或作为主服务镜像发布。** 该版本不执行迁移、轮询或计费。主应用和管理端仍从 release 正常构建。

从包含完整历史的仓库根目录执行，先确认本机已安装项目所需的 Rust 工具链与构建依赖：

```bash
set -euo pipefail
base=457fc8442fd3dee218ce52f26f116cd3455b3c9a
dest=$(mktemp -d)
test -n "$dest"
git archive "$base" backend/src backend/build.rs backend/Cargo.toml backend/Cargo.lock frontend/src | tar -xf - -C "$dest"
git -C "$dest" apply --check < ops/stats-guard/production.diff
git -C "$dest" apply < ops/stats-guard/production.diff
cargo build --manifest-path "$dest/backend/Cargo.toml" --target-dir "$dest/target" --release --locked
printf '统计服务制品：%s\n' "$dest/target/release/tokensbyte-server"
```

v4 仅允许 `HOST=127.0.0.1` 和 `PORT=39624`，留空 `CORS_ORIGINS`。通过受控环境注入 `DATABASE_URL` 与匹配主应用的 `JWT_SECRET`，切勿提交实际值。每实例鉴权/明细、轻量、重型三个连接池各 2 条（总上限 6，空闲 30 秒回收）；数据库会话默认只读、无并行、禁 JIT。v3 在 39623 保留供排空和回退。禁止把主应用、导出、异步任务、计费和结算切到这里。

## 统计路径与一致性

- 只代理 `GET /api/v1/logs` 和管理员的 `POST /api/v1/users/consumption/stats_batch`。两类汇总事务使用 `SET LOCAL statement_timeout='60s'`，应用层总执行预算 60 秒。认证、明细列表的默认语句上限仍是 2.5 秒，等锁上限仍是 300 ms。不修改全局参数。一次请求包含多条语句时，客户端总预算先到不等于 PostgreSQL 已立即停止最后一条语句。
- 进程内合并同键请求，每节点每类最多 2 个统计事务，三节点共用 6 把非阻塞事务咨询锁（轻量 3、重型 3）；锁忙或超时不排长队，失败缓存 4 秒。带 `X-Stats-Meta: 1` 的页面仍能取得列表和分页下界，不把空统计当作 0；旧客户端沿用 429。批量消费统计维持原有历史日表与实时分段计算，不套用日志页分类。
- 管理员纯时间范围（可带页面动作标签）走按需预聚合。首次从原表一次读取指定半开区间，按 UTC 整点、动作分组，同时统计请求、成功、失败、成本、赠送；再将完整的北京时间自然日由小时桶合并。视觉合并图片、视频、视频增强、视觉模型、视觉；未识别动作及 NULL 只计入全部。状态 0 仍按旧口径计入失败。金额沿用 float8，分组求和顺序改变可能有浮点尾差，不参与计费写入。
- 查询优先读完整日，其次读小时；首尾不完整小时只允许沿用原始精确截点，其他非整点切分重新读取精确范围。每次只取同一份数据库快照。按解析后的毫秒边界判断，结束时间不重复加 1 ms。常规查询最多一个日历月，服务端 32 天仅为预聚合容量上界，兼容夏令时。用户范围、模型、状态、搜索等附加筛选、未知动作、无起止或超出预聚合上界的请求沿用原 SQL，不扩大权限。
- 普通日志列表每次重新鉴权、查明细。按管理员身份隔离，单实例最多 16 份汇总，全部缓存合计最多 256 条，从查询开始计时 45 秒内可跨标签或复用子区间，命中不延长有效期。历史退款、补结算或删除将在过期后下次查询重新读取；长查询本身仍可能返回查询开始时的状态。不是永久报表表，也没有后台定时全量扫描、触发器或复制槽。不同节点、过期、进程重启、冷启动仍需回源。元数据 `source` 为 `day`、`hour`、`day+hour` 或 `direct`；结合 `state`、`as_of` 区分新算和复用。

- 钱包明细单独使用 `wallet_summary=1`。管理员指定有效用户并查询站点时区的完整历史日时，直接汇总 `usage_daily_stats`，返回 `source=wallet_day`。跳过原始明细、日志分页和小时缓存。日表有缺口时不报告部分金额。实时、跨今日或带额外筛选的请求仍走常规路径。

当前上线、验收与回退见 [v4 操作记录](v4-runbook.md)；之前的索引部署见 [v3 操作记录](v3-runbook.md)。

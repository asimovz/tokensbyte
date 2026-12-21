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

运行时仅监听回环地址，设置 `HOST=127.0.0.1` 和 `PORT=39621` 或 `PORT=39622`（每个实例只绑定一个端口），留空 `CORS_ORIGINS`。通过受控环境注入 `DATABASE_URL` 与匹配主应用的 `JWT_SECRET`，切勿提交实际值。每个实例的独立连接池上限为 3。

滚动发布时先确认数据库连接余量，在空闲端口并行启动候选实例。验证健康和鉴权后，仅将下方两个精确路径切换至新端口，检查配置并优雅重载 Nginx。保留旧实例供在途请求完成和回退。前端应先在全部节点放好新静态资源，再原子替换各节点的入口，保留旧资源。

仅将 `GET /api/v1/logs` 及管理员的 `POST /api/v1/users/consumption/stats_batch` 分流至此服务，其他业务请求仍交由主应用处理。更换基线前需重新核对鉴权、统计查询和前端降级行为。

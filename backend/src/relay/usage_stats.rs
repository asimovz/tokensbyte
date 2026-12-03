/*
 * tokensbyte opensource
 * (c) 2026 tokensbyte.ai
 * @copyright      Copyright netbcloud/wstianxia
 * @license        MIT (https://www.tokensbyte.ai/)
 */

use crate::error::AppResult;
use crate::AppState;
use chrono::{DateTime, NaiveDate, Utc};
use chrono_tz::Tz;
use std::sync::Arc;

/// 归档表 `stat_date` 使用**站点默认 timedisplay** 分桶（全站统一日历）。
async fn archive_timezone(state: &Arc<AppState>) -> Tz {
    let tz_name = crate::relay::relay_settings::get_cached_site_timezone(&state.db).await;
    crate::time_system::parse_timedisplay(&tz_name)
}

/// 本地日历日半开区间 `[start, end)`（end = 次日零点）。
fn local_day_range_rfc3339(day: NaiveDate, tz: Tz) -> (String, String) {
    let b = crate::time_system::period::local_calendar_day_bounds(day, tz.name());
    (b.start_rfc3339, b.end_rfc3339)
}

/// 日聚合 upsert 模板（`?` 占位）。按日批次调用，避免周扫放大。
fn stats_upsert_sql_template() -> String {
    "INSERT INTO usage_daily_stats (
        stat_date, user_id, model, token_id, channel_id, action_type,
        total_requests, total_tokens, total_cost, total_pre_deduct_gift, success_count, fail_count
    )
    SELECT
        ?::DATE,
        user_id,
        model,
        COALESCE(token_id, -1),
        COALESCE(channel_id, -1),
        COALESCE(action_type, ''),
        COUNT(*),
        SUM(prompt_tokens + completion_tokens),
        SUM(cost),
        SUM(pre_deduct_gift),
        COUNT(*) FILTER (WHERE status_code >= 200 AND status_code < 400),
        COUNT(*) FILTER (WHERE status_code < 200 OR status_code >= 400)
    FROM logs
    WHERE created_at >= ?::timestamptz AND created_at < ?::timestamptz
      AND is_completed = 1
    GROUP BY 1, 2, 3, 4, 5, 6
    ON CONFLICT (stat_date, user_id, model, token_id, channel_id, action_type)
    DO UPDATE SET
        total_requests = EXCLUDED.total_requests,
        total_tokens = EXCLUDED.total_tokens,
        total_cost = EXCLUDED.total_cost,
        total_pre_deduct_gift = EXCLUDED.total_pre_deduct_gift,
        success_count = EXCLUDED.success_count,
        fail_count = EXCLUDED.fail_count".to_string()
}

/// 跨节点互斥锁名：三节点定时、启动回填、手动校准共用一把，同一时刻只有一个在跑。
const SYNC_LOCK_KEY: &str = "cron_daily_stats";

/// 会话级 advisory 锁防三节点同扫 logs（12-04 池耗尽根因）：加锁/解锁必须同一连接，
/// 故独占一条池连接直至任务结束再显式释放；进程崩溃连接断开时由 PG 自动释放。
async fn perform_batch_sync(
    state: &Arc<AppState>,
    start: NaiveDate,
    end: NaiveDate,
    task_name: &str,
) -> AppResult<()> {
    if start >= end {
        tracing::info!(
            "[{}] 落地表数据已是最新，无需同步。范围: {:?} 至 {:?}",
            task_name,
            start,
            end
        );
        return Ok(());
    }

    let mut lock_conn = state.db.pool.acquire().await?;
    let got: bool = match sqlx::query_scalar::<_, bool>(&state.db.format_query(
        "SELECT pg_try_advisory_lock(hashtext(?))",
    ))
    .bind(SYNC_LOCK_KEY)
    .fetch_one(&mut *lock_conn)
    .await
    {
        Ok(got) => got,
        // SQL 报错不能当成「其他节点持锁」：那会让调用方把当天标记成已同步，汇总表静默缺一天
        Err(e) => {
            tracing::error!(
                "[{}] 同步锁申请失败（非其他节点持锁），本次同步中止: {:?}",
                task_name,
                e
            );
            return Err(e.into());
        }
    };
    if !got {
        tracing::info!(
            "[{}] 其他节点持有同步锁，本节点跳过。范围: {:?} 至 {:?}",
            task_name,
            start,
            end
        );
        return Ok(());
    }

    let result = run_batch_sync_days(state, start, end, task_name).await;

    if let Err(e) = sqlx::query(&state.db.format_query(
        "SELECT pg_advisory_unlock(hashtext(?))",
    ))
    .bind(SYNC_LOCK_KEY)
    .execute(&mut *lock_conn)
    .await
    {
        tracing::warn!(
            "[{}] 释放同步锁失败（连接关闭时将自动释放）: {:?}",
            task_name,
            e
        );
    }
    result
}

/// 按本地自然日推进；失败即中止；批间间隔让出 IO/连接池。
async fn run_batch_sync_days(
    state: &Arc<AppState>,
    start: NaiveDate,
    end: NaiveDate,
    task_name: &str,
) -> AppResult<()> {
    use chrono::Duration;

    let archive_tz = archive_timezone(state).await;
    let sql = state.db.format_query(&stats_upsert_sql_template());

    tracing::info!(
        "[{}] 开始按日分批数据同步: {:?} 至 {:?} (archive_tz={})",
        task_name,
        start,
        end,
        archive_tz.name()
    );

    let mut current_day = start;
    while current_day < end {
        let (start_str, end_str) = local_day_range_rfc3339(current_day, archive_tz);
        match sqlx::query(&sql)
            .bind(current_day)
            .bind(&start_str)
            .bind(&end_str)
            .execute(&state.db.pool)
            .await
        {
            Ok(done) => {
                tracing::info!(
                    "[{}] 同步 {} 成功，落地行数: {}",
                    task_name,
                    current_day,
                    done.rows_affected()
                );
            }
            Err(e) => {
                tracing::error!("[{}] 同步 {} 失败: {:?}", task_name, current_day, e);
                return Err(e.into());
            }
        }

        current_day += Duration::days(1);
        if current_day < end {
            // 批间 3s：摊平日级索引扫的随机 IO 峰值（12-04 80ms 间隔叠加三节点同跑打爆池）
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        }
    }

    tracing::info!("[{}] 数据同步任务顺利执行完毕。", task_name);
    Ok(())
}

static LAST_SYNC_DATE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

#[inline]
fn local_ymd_num(local: chrono::DateTime<Tz>) -> u32 {
    use chrono::Datelike;
    (local.year() as u32) * 10000 + (local.month() as u32) * 100 + (local.day() as u32)
}

/// 睡到站点时区下一次 00:40 再跑增量同步（与 0 点上游风暴/日切高峰错峰，12-04）；
/// 当日 00:40–01:00 窗内失败则 5 分钟重试，避免全天空转。
pub async fn run_daily_stats_loop(
    state: Arc<AppState>,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) {
    use chrono::{Duration, Timelike};

    loop {
        let _ = sync_daily_stats(&state).await;

        let archive_tz = archive_timezone(&state).await;
        let local_now = chrono::Utc::now().with_timezone(&archive_tz);
        let today_num = local_ymd_num(local_now);
        let retry_in_window = local_now.hour() == 0
            && local_now.minute() >= 40
            && LAST_SYNC_DATE.load(std::sync::atomic::Ordering::Relaxed) != today_num;

        let wait = if retry_in_window {
            std::time::Duration::from_secs(300)
        } else {
            let next_naive = if local_now.hour() == 0 && local_now.minute() < 40 {
                local_now.date_naive().and_hms_opt(0, 40, 0).unwrap()
            } else {
                (local_now.date_naive() + Duration::days(1))
                    .and_hms_opt(0, 40, 0)
                    .unwrap()
            };
            match next_naive.and_local_timezone(archive_tz).single() {
                Some(next_local) => (next_local.with_timezone(&chrono::Utc) - chrono::Utc::now())
                    .to_std()
                    .unwrap_or(std::time::Duration::from_secs(60))
                    .max(std::time::Duration::from_secs(1)),
                None => std::time::Duration::from_secs(3600),
            }
        };

        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = shutdown_rx.changed() => {
                tracing::info!("[CronTask] DailyStatsSync 定时任务已优雅关闭退出");
                return;
            }
        }
    }
}

/// 定时增量更新最近 3 天（站点 timedisplay 本地日切后 00:40 触发）
pub async fn sync_daily_stats(state: &Arc<AppState>) -> AppResult<()> {
    use chrono::{Duration, Timelike};

    let archive_tz = archive_timezone(state).await;
    let local_now = chrono::Utc::now().with_timezone(&archive_tz);
    if local_now.hour() != 0 || local_now.minute() < 40 {
        return Ok(());
    }

    let today_date_num = local_ymd_num(local_now);
    if LAST_SYNC_DATE.load(std::sync::atomic::Ordering::Relaxed) == today_date_num {
        return Ok(());
    }

    let today = local_now.date_naive();
    let three_days_ago = today - Duration::days(3);
    tracing::info!(
        "[CronDailyStats] 凌晨增量同步启动: {} → {} (tz={})",
        three_days_ago,
        today,
        archive_tz.name()
    );

    match perform_batch_sync(state, three_days_ago, today, "CronDailyStats").await {
        Ok(()) => {
            tracing::info!("[CronDailyStats] 凌晨增量同步成功完成");
            LAST_SYNC_DATE.store(today_date_num, std::sync::atomic::Ordering::Relaxed);
        }
        Err(e) => tracing::error!("[CronDailyStats] 凌晨增量同步失败: {:?}", e),
    }
    Ok(())
}

/// 启动时后台回填（自动推断起点，按日推进）
pub async fn backfill_usage_daily_stats_on_startup(state: &Arc<AppState>) -> AppResult<()> {
    use chrono::Duration;

    let archive_tz = archive_timezone(state).await;
    let today_date = chrono::Utc::now().with_timezone(&archive_tz).date_naive();
    let yesterday_date = today_date - Duration::days(1);

    let max_date_val: Option<NaiveDate> = sqlx::query_scalar(
        &state
            .db
            .format_query("SELECT MAX(stat_date) FROM usage_daily_stats"),
    )
    .fetch_one(&state.db.pool)
    .await
    .unwrap_or(None);

    let start_date = match max_date_val {
        Some(max_d) if max_d >= yesterday_date => {
            tracing::info!(
                "[BackfillDailyStats] 落地表数据已是最新 (最大日期: {:?})，跳过回填。",
                max_d
            );
            return Ok(());
        }
        Some(max_d) => max_d - Duration::days(1),
        None => {
            let min_created_at: Option<DateTime<Utc>> =
                sqlx::query_scalar(&state.db.format_query("SELECT MIN(created_at) FROM logs"))
                    .fetch_one(&state.db.pool)
                    .await
                    .unwrap_or(None);
            match min_created_at {
                Some(min_ts) => min_ts.with_timezone(&archive_tz).date_naive(),
                None => {
                    tracing::info!("[BackfillDailyStats] logs 表中无任何日志，无需回填。");
                    return Ok(());
                }
            }
        }
    };

    perform_batch_sync(state, start_date, today_date, "StartupBackfill").await
}

/// 超级管理员手动校准入口
pub async fn manual_sync_usage_stats(
    state: &Arc<AppState>,
    start_date: Option<String>,
    end_date: Option<String>,
) -> AppResult<()> {
    use chrono::Duration;

    let archive_tz = archive_timezone(state).await;
    let local_now = chrono::Utc::now().with_timezone(&archive_tz);
    let start = crate::api::date_helper::parse_to_naive_date(
        start_date.as_deref(),
        (local_now - Duration::days(30)).date_naive(),
        archive_tz,
    );
    let end = crate::api::date_helper::parse_to_naive_date(
        end_date.as_deref(),
        local_now.date_naive(),
        archive_tz,
    );

    // 含终止日当天 → 半开上界为 end+1 零点
    perform_batch_sync(state, start, end + Duration::days(1), "AdminManualSync").await
}

/// 按时间切片汇总模型消耗（历史归档表 + logs 实时段）
pub async fn query_model_stats_by_slices(
    db: &crate::db::Database,
    user_id_filter: Option<&str>,
    slices: &crate::api::date_helper::QueryTimeSlice,
) -> AppResult<std::collections::HashMap<String, (i64, f64, i64)>> {
    let mut model_map = std::collections::HashMap::new();

    if slices.has_history_days {
        #[derive(sqlx::FromRow)]
        struct ModelHistRow {
            model: String,
            cost: Option<f64>,
            tokens: Option<i64>,
            count: Option<i64>,
        }

        let mut sql = String::from(
            "SELECT model, SUM(total_cost) as cost, CAST(SUM(total_tokens) AS BIGINT) as tokens, \
             CAST(SUM(total_requests) AS BIGINT) as count FROM usage_daily_stats WHERE ",
        );
        let mut binds = Vec::new();
        if let Some(uid) = user_id_filter {
            sql.push_str("user_id = ? AND ");
            binds.push(uid.to_string());
        }
        sql.push_str(&slices.history_cond("stat_date"));
        sql.push_str(" GROUP BY model");

        let formatted_sql = db.format_query(&sql);
        let mut q = sqlx::query_as::<_, ModelHistRow>(&formatted_sql);
        for bind_val in &binds {
            q = q.bind(bind_val);
        }
        let hist_rows = q
            .bind(slices.hist_start_date)
            .bind(slices.hist_end_date)
            .fetch_all(&db.pool)
            .await?;
        for row in hist_rows {
            let entry = model_map.entry(row.model).or_insert((0i64, 0.0f64, 0i64));
            entry.0 += row.count.unwrap_or(0);
            entry.1 += row.cost.unwrap_or(0.0);
            entry.2 += row.tokens.unwrap_or(0);
        }
    }

    #[derive(sqlx::FromRow)]
    struct ModelTodayRow {
        model: String,
        cost: Option<f64>,
        tokens: Option<i64>,
        count: i64,
    }

    for r_slice in slices.realtime_slices() {
        let mut sql = String::from(
            "SELECT model, SUM(cost) as cost, \
             (COALESCE(SUM(prompt_tokens), 0) + COALESCE(SUM(completion_tokens), 0))::bigint as tokens, \
             COUNT(*) as count FROM logs WHERE ",
        );
        let mut binds = Vec::new();
        if let Some(uid) = user_id_filter {
            sql.push_str("user_id = ? AND ");
            binds.push(uid.to_string());
        }
        sql.push_str(&r_slice.sql_cond("created_at"));
        sql.push_str(" GROUP BY model");

        let formatted_sql = db.format_query(&sql);
        let mut q = sqlx::query_as::<_, ModelTodayRow>(&formatted_sql);
        for bind_val in &binds {
            q = q.bind(bind_val);
        }
        let rows = q
            .bind(&r_slice.start)
            .bind(&r_slice.end)
            .fetch_all(&db.pool)
            .await?;
        for row in rows {
            let entry = model_map.entry(row.model).or_insert((0i64, 0.0f64, 0i64));
            entry.0 += row.count;
            entry.1 += row.cost.unwrap_or(0.0);
            entry.2 += row.tokens.unwrap_or(0);
        }
    }

    Ok(model_map)
}

/// 按自然日汇总模型消耗（仅 `usage_daily_stats` 归档表）。
/// 返回 `stat_date -> model -> (count, cost, tokens)`，用于仪表盘明细近几日批量读取，避免按日循环查询。
pub async fn query_model_daily_stats_history(
    db: &crate::db::Database,
    user_id_filter: Option<&str>,
    start_date: NaiveDate,
    end_date: NaiveDate,
) -> AppResult<std::collections::HashMap<String, std::collections::HashMap<String, (i64, f64, i64)>>>
{
    #[derive(sqlx::FromRow)]
    struct ModelDayHistRow {
        date: String,
        model: String,
        cost: Option<f64>,
        tokens: Option<i64>,
        count: Option<i64>,
    }

    let mut sql = String::from(
        "SELECT stat_date::text as date, model, SUM(total_cost) as cost, \
         CAST(SUM(total_tokens) AS BIGINT) as tokens, \
         CAST(SUM(total_requests) AS BIGINT) as count \
         FROM usage_daily_stats WHERE ",
    );
    let mut binds = Vec::new();
    if let Some(uid) = user_id_filter {
        sql.push_str("user_id = ? AND ");
        binds.push(uid.to_string());
    }
    sql.push_str("stat_date >= ? AND stat_date <= ? GROUP BY stat_date, model");

    let formatted_sql = db.format_query(&sql);
    let mut q = sqlx::query_as::<_, ModelDayHistRow>(&formatted_sql);
    for bind_val in &binds {
        q = q.bind(bind_val);
    }
    let rows = q
        .bind(start_date)
        .bind(end_date)
        .fetch_all(&db.pool)
        .await?;

    let mut by_date: std::collections::HashMap<
        String,
        std::collections::HashMap<String, (i64, f64, i64)>,
    > = std::collections::HashMap::new();
    for row in rows {
        let day_map = by_date.entry(row.date).or_default();
        let entry = day_map.entry(row.model).or_insert((0i64, 0.0f64, 0i64));
        entry.0 += row.count.unwrap_or(0);
        entry.1 += row.cost.unwrap_or(0.0);
        entry.2 += row.tokens.unwrap_or(0);
    }
    Ok(by_date)
}

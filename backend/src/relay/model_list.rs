/*
 * tokensbyte opensource
 * (c) 2026 tokensbyte.ai
 * @copyright      Copyright netbcloud/wstianxia
 * @license        MIT (https://www.tokensbyte.ai/)
 */

//! GET /v1/models & GET /api/v3/models
//! 返回**该令牌真发得通**的模型：该用户等级配置的模型 ∩ 令牌模型白名单。
//! 模型广场的「是否展示」开关只影响广场页面，不参与本接口。
//! 响应格式兼容 OpenAI 标准（火山方舟 /api/v3/models 格式与 OpenAI 一致）。

use crate::api::user_models::accessible_mids_for_user;
use crate::models::ApiToken;
use crate::{error::AppResult, AppState};
use axum::{
    extract::{Extension, State},
    Json,
};
use serde_json::json;
use std::sync::Arc;

/// GET /v1/models | /api/v3/models — 获取可用模型列表
pub async fn list_models(
    State(state): State<Arc<AppState>>,
    Extension(token): Extension<ApiToken>,
) -> AppResult<Json<serde_json::Value>> {
    // 查询已启用的模型及其分类信息
    let models: Vec<crate::models::Model> = sqlx::query_as(
        &state
            .db
            .format_query("SELECT * FROM models WHERE is_active = 1 ORDER BY id ASC"),
    )
    .fetch_all(&state.db.pool)
    .await?;

    let providers: Vec<crate::models::ModelProvider> = sqlx::query_as(
        &state
            .db
            .format_query("SELECT * FROM model_providers WHERE is_active = 1"),
    )
    .fetch_all(&state.db.pool)
    .await?;

    // 该令牌所属用户等级配置的模型（与用户模型抽屉、选渠判据同源）。
    // 取数失败直接上抛，不降级成空集合或全量列表。
    let allowed_mids = accessible_mids_for_user(&state, &token.user_id).await?;

    let mut data: Vec<serde_json::Value> = Vec::new();

    for m in &models {
        // 等级收窄：该用户等级没有渠道配到的模型不返回
        if !allowed_mids.contains(&m.mid) {
            continue;
        }

        // 令牌级模型白名单（与 relay/proxy.rs 的拦截同源），空 = 不限制
        if !token.is_model_allowed(&m.model_id) {
            continue;
        }

        // 解析 owned_by（取 provider 名称，兜底 "system"）
        let owned_by = m
            .provider_id
            .and_then(|pid| providers.iter().find(|p| p.id == pid))
            .map(|p| p.name_en.as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                m.provider_id
                    .and_then(|pid| providers.iter().find(|p| p.id == pid))
                    .map(|p| p.name.as_str())
            })
            .unwrap_or("system");

        // 将 created_at 字符串解析为 Unix 时间戳（秒）
        let created = parse_timestamp(&m.created_at);

        data.push(json!({
            "id": m.model_id,
            "object": "model",
            "created": created,
            "owned_by": owned_by,
        }));
    }

    // 按 model_id 去重（同一 model_id 可能因不同定价方案存在多条记录）
    let mut seen = std::collections::HashSet::new();
    data.retain(|item| {
        let id = item["id"].as_str().unwrap_or("").to_string();
        seen.insert(id)
    });

    Ok(Json(json!({
        "object": "list",
        "data": data,
    })))
}

/// 将数据库时间字符串解析为 Unix 时间戳（秒）
/// 支持多种格式，解析失败时返回 0
fn parse_timestamp(s: &str) -> i64 {
    // 尝试 ISO 8601 / PostgreSQL 默认格式
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f") {
        return dt.and_utc().timestamp();
    }
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f") {
        return dt.and_utc().timestamp();
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return dt.timestamp();
    }
    0
}

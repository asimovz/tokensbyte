/*
 * tokensbyte opensource
 * (c) 2026 tokensbyte.ai
 * @copyright      Copyright netbcloud/wstianxia
 * @license        MIT (https://www.tokensbyte.ai/)
 */

//! Relay: Native protocol passthrough for Google Gemini & Volcengine.
//! Provides direct-path endpoints that mirror the vendor's own API surface,
//! while still running through the gateway's auth / billing / logging pipeline.

use super::proxy;
use super::upstream_headers;
use super::url_utils::join_url;
use crate::models::ApiToken;
use crate::{
    error::{AppError, AppResult},
    AppState,
};
use axum::{
    extract::{Extension, Path, Query, State},
    response::{IntoResponse, Response},
    Json,
};
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

// ═══════════════════════════════════════════════════════════════
//  Google Gemini Native:
//    POST /v1beta/models/{model}:generateContent
//    POST /v1beta/models/{model}:streamGenerateContent
//  路径聊天/生图共用；入口类别由模型名 / body 推断（默认聊天）。
// ═══════════════════════════════════════════════════════════════

/// Gemini 原生入口类别：body 含 IMAGE/imageConfig，或模型名含 image → 图片；否则聊天。
fn gemini_native_entry_category(model: &str, body: Option<&serde_json::Value>) -> &'static str {
    if let Some(v) = body {
        let has_image_modality = v
            .pointer("/generationConfig/responseModalities")
            .and_then(|m| m.as_array())
            .is_some_and(|mods| {
                mods.iter()
                    .any(|m| m.as_str().is_some_and(|s| s.eq_ignore_ascii_case("IMAGE")))
            });
        if has_image_modality || v.pointer("/generationConfig/imageConfig").is_some() {
            return "图片";
        }
    }
    if model.to_ascii_lowercase().contains("image") {
        return "图片";
    }
    "聊天"
}

pub async fn gemini_proxy(
    State(state): State<Arc<AppState>>,
    Extension(token): Extension<ApiToken>,
    Path(model_action): Path<String>,
    Query(query_params): Query<HashMap<String, String>>,
    body: axum::body::Bytes,
) -> AppResult<Response> {
    let request_content_str = String::from_utf8_lossy(&body).to_string();
    // 单次解析，类别推断 / stream 判定 / 计费特征共用
    let body_json = serde_json::from_str::<serde_json::Value>(&request_content_str).ok();
    // model_action = "gemini-2.0-flash:generateContent"
    let (model, action) = model_action
        .split_once(':')
        .ok_or_else(|| AppError::BadRequest("Invalid path: expected {model}:{action}".into()))?;

    // access 前用入口推断；access 后日志/计费用 resolved_cat
    let entry_cat = gemini_native_entry_category(model, body_json.as_ref());
    let entry_ep = format!("/v1beta/models/{}:{}", model, action);

    // 1. Token 模型权限校验（渠道选择前快速拦截）
    proxy::check_model_permission(&state, &token, model, &entry_ep, Some(entry_cat)).await?;

    let ctx = proxy::get_user_context(&state, &token.user_id).await?;

    let mut ha = crate::relay::ha::HaAttempt::begin(&state, token.high_availability).await;

    while ha.cont() {
        let start_time = std::time::Instant::now();
        // 2. 渠道选择
        let channel = match proxy::select_channel_for_model(
            &state,
            &token,
            model,
            &ctx.user_group,
            &ctx.level_id,
            &entry_ep,
            &ha.exclude_aids,
            !ha.had_upstream,
            Some(entry_cat),
        )
        .await
        {
            Ok(c) => c,
            Err(e) => {
                ha.on_select_err(e);
                break;
            }
        };

        // 3. 预扣费检查（带 channel 精确匹配同名模型的预扣费金额，同时获取 Model 供下游复用）
        let (pre_deduction, db_model, resolved_cat) =
            match proxy::check_access(&state, &token, model, &ctx, Some(entry_cat), Some(&channel))
                .await
            {
                Ok(v) => v,
                Err(e) => {
                    ha.on_access_err(e);
                    break;
                }
            };

        // 模型映射：仅图片类走分辨率档；聊天等跳过 body 解析
        let (resolved_model, mapping_source) = if resolved_cat.contains("图片") {
            super::router::resolve_model_body(
                &channel,
                model,
                db_model.as_ref(),
                body_json.as_ref(),
            )
        } else {
            super::router::resolve_model(&channel, model, db_model.as_ref(), None)
        };

        // Build upstream query: replace key with channel's real key, keep other params (e.g. alt=sse)
        let mut qs = format!("key={}", channel.api_key);
        for (k, v) in &query_params {
            if k != "key" {
                qs.push_str(&format!("&{}={}", k, v));
            }
        }
        let url = format!(
            "{}?{}",
            join_url(
                &channel.base_url,
                &format!("/v1beta/models/{}:{}", resolved_model, action)
            ),
            qs
        );
        tracing::info!(
            "[Native] 模型={} URL={}",
            model,
            super::forward::mask_key_in_string(&url, &channel.api_key)
        );

        // endpoint 格式: 系统入口路径|上游实际路径（映射后模型名），与 image/chat 端点保持一致
        let endpoint = format!(
            "/v1beta/models/{}:{}|/v1beta/models/{}:{}",
            model, action, resolved_model, action
        );
        let mut is_stream = if action.starts_with("streamGenerateContent") {
            1
        } else {
            0
        };
        if body_json
            .as_ref()
            .and_then(|j| j.get("stream"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            is_stream = 1;
        }

        // 【一条日志原则】请求前预记录日志（HA 重试复用同一条）
        if ha.pending_log_id.is_none() {
            ha.set_pending(
                proxy::record_pending_log(proxy::PendingLog {
                    state: &state,
                    user_id: &token.user_id,
                    token_id: token.id,
                    model: model,
                    endpoint: &endpoint,
                    is_stream: is_stream,
                    request_content: Some(&request_content_str),
                    upstream_url: Some(&url),
                    channel: &channel,
                    billing_model_hint: None,
                    plugin_tag: None,
                    category: Some(resolved_cat.as_str()),
                    db_model: db_model.as_ref(),
                    forward_eid: None,
                    requested_log_id: None,
                })
                .await,
            );
        }

        let bill_ctx = crate::relay::ha::HaBillCtx::new(&state, &token, model, &endpoint)
            .category(resolved_cat.as_str())
            .db(db_model.as_ref());

        let native_builder = crate::services::http_client::with_timeout_if(
            state
                .http_client
                .post(&url)
                .header("Content-Type", "application/json")
                .body(body.to_vec()),
            is_stream == 0,
            ha.attempt_timeout(),
        );
        let resp = match native_builder.send().await {
            Ok(r) => r,
            Err(e) => {
                let err_msg = e.to_string();
                let latency_ms = start_time.elapsed().as_millis() as u32;
                let bill = crate::relay::ha::FailBill::transport(
                    latency_ms,
                    err_msg.clone(),
                    &request_content_str,
                    request_content_str.clone(),
                )
                .content(None)
                .client(err_msg)
                .stream(is_stream);
                let err = crate::relay::ha::HaAttempt::park(&ha.buf(), bill, None);
                if ha.fail(&bill_ctx, &channel, err, Some(&url)).await {
                    ha.bump();
                    continue;
                }
                break;
            }
        };

        let status = resp.status().as_u16();

        if !resp.status().is_success() {
            let upstream_hdrs = resp.headers().clone();
            let err = resp.text().await.unwrap_or_default();
            let latency_ms = start_time.elapsed().as_millis() as u32;
            let bill = crate::relay::ha::FailBill::http(
                latency_ms,
                status,
                err,
                &request_content_str,
                request_content_str.clone(),
            )
            .content(None)
            .stream(is_stream);
            let err = crate::relay::ha::HaAttempt::park(&ha.buf(), bill, Some(upstream_hdrs));
            if ha.fail(&bill_ctx, &channel, err, Some(&url)).await {
                ha.bump();
                continue;
            }
            break;
        }

        // 预扣费
        let pre_deduct_gift = match proxy::pre_deduct_or_intercept(
            &state,
            &token,
            &channel,
            model,
            pre_deduction,
            &endpoint,
            start_time,
            is_stream,
            &request_content_str,
            &request_content_str,
            None,
            ha.pending_log_id,
            db_model.as_ref(),
            Some(resolved_cat.as_str()),
        )
        .await
        {
            Ok(g) => g,
            Err(e) => {
                ha.on_access_err(e);
                break;
            }
        };

        // 查询计费规则（复用 db_model，流式/非流式共用）
        let mut db_rule =
            proxy::get_model_billing_rule(&state, model, Some(&channel), db_model.as_ref()).await;

        if action.starts_with("streamGenerateContent") || is_stream == 1 {
            let ms = start_time.elapsed().as_millis() as u32;
            ha.ok(&state, &channel, &url, ms).await;
            return Ok(crate::relay::stream::handle_native_stream(
                state.clone(),
                token.clone(),
                channel.clone(),
                model.to_string(),
                resp,
                ctx.clone(),
                request_content_str.clone(),
                start_time,
                endpoint.clone(),
                Some(request_content_str.clone()),
                pre_deduction,
                pre_deduct_gift,
                endpoint.clone(),
                None,
                ha.pending_log_id,
                db_model.clone(),
                db_rule,
                resolved_cat.clone(),
            )
            .await
            .into_response());
        } else {
            let upstream_hdrs = resp.headers().clone();
            let data = resp.bytes().await?;
            let response_content_str = String::from_utf8_lossy(&data).to_string();

            // 提取 token 用量（Gemini usageMetadata / OpenAI usage）
            let usage = crate::relay::usage_extractor::parse_usage(&response_content_str);

            let empty = serde_json::json!({});
            let mut features = crate::relay::usage_extractor::extract_request_features(
                body_json.as_ref().unwrap_or(&empty),
            );
            // 用响应中的实际图片数量覆盖（Gemini 生图场景）
            if let Some(resp_count) =
                crate::relay::usage_extractor::count_response_images(&response_content_str)
            {
                features.image_count = Some(resp_count);
            }
            crate::relay::usage_extractor::enrich_features_from_usage(&mut features, &usage);
            let (cost, detail) = crate::relay::calculate_relay_cost(
                &state,
                db_model.as_ref(),
                db_rule.as_mut(),
                &channel,
                &ctx,
                &usage,
                &features,
                mapping_source.as_deref(),
                &model,
                &resolved_model,
            )
            .await;
            tracing::info!(
                "[Gemini] 模型={} 输入Tokens={} 输出Tokens={} 扣费={:.6}",
                model,
                usage.prompt,
                usage.completion,
                cost
            );

            let latency_ms = start_time.elapsed().as_millis() as u32;
            // 【连接保护】计费放入独立 task（resolved_cat 随闭包移入，无额外 clone）
            {
                let state = state.clone();
                let token = token.clone();
                let channel = channel.clone();
                let model = model.to_string();
                let endpoint = endpoint.clone();
                let request_content = request_content_str.clone();
                let response_content = response_content_str.clone();
                let pending_log_id = ha.pending_log_id;
                tokio::spawn(async move {
                    proxy::record_and_bill_inner(proxy::BillRecord {
                        state: &state,
                        token: &token,
                        channel: &channel,
                        model: &model,
                        prompt_tokens: usage.prompt,
                        completion_tokens: usage.completion,
                        cached_tokens: usage.cached,
                        cost: cost,
                        pre_deducted: pre_deduction,
                        pre_deduct_gift: pre_deduct_gift,
                        status_code: 200,
                        endpoint: &endpoint,
                        error_msg: None,
                        latency_ms: latency_ms,
                        is_stream: is_stream,
                        request_content: Some(request_content.clone()),
                        response_content: Some(response_content),
                        upstream_req_content: Some(request_content),
                        billing_detail: Some(detail),
                        hint_category: Some(resolved_cat.as_str()),
                        pending_log_id: pending_log_id,
                        billing_model_hint: None,
                        plugin_tag: None,
                        db_model: db_model.as_ref(),
                        time_multiplier: db_rule.as_ref().map(|r| r.applied_multiplier),
                        cache_write_5m: None,
                        cache_write_1h: None,
                    })
                    .await;
                });
            }
            ha.ok(&state, &channel, &url, latency_ms).await;
            return Ok(upstream_headers::json_with_upstream_headers(
                &upstream_hdrs,
                data,
            ));
        }
    } // end while

    Err(ha
        .finish(
            &crate::relay::ha::HaBillCtx::new(&state, &token, model, &entry_ep).category(entry_cat),
        )
        .await)
}

// 素材代理 API 白名单（单资源读写删做归属校验；列表按本地归属过滤，确保数据隔离）
const ARK_ASSET_ACTIONS: &[&str] = &[
    "CreateAsset",
    "GetAsset",
    "UpdateAsset",
    "ListAssets",
    "CreateAssetGroup",
    "GetAssetGroup",
    "UpdateAssetGroup",
    "ListAssetGroups",
    "DeleteAsset",
    "DeleteAssetGroup",
];

// 透传分支专属：非素材类、原样转发到上游的动作（不做归属校验/记录，商业签名分支不识别）
const ARK_PASSTHROUGH_EXTRA_ACTIONS: &[&str] =
    &["CreateVisualValidateSession", "GetVisualValidateResult"];

// 以下隔离辅助函数为纯 DB/JSON 逻辑，同时服务于商业分支与上游素材透传分支，解除门控（逻辑零改动）
/// 加载当前用户在本插件命名空间下拥有的 Ark 资源 ID 集合
async fn load_owned_ark_ids(
    state: &AppState,
    table: &str,
    id_col: &str,
    user_id: &str,
    plugin_ns: &str,
) -> HashSet<String> {
    // table/id_col 仅来自内部常量，禁止外部输入
    let sql = state.db.format_query(&format!(
        "SELECT {id_col} FROM {table} WHERE user_id = ? AND plugin_ns = ? \
         AND {id_col} IS NOT NULL AND {id_col} != ''"
    ));
    let rows: Vec<(String,)> = sqlx::query_as(&sql)
        .bind(user_id)
        .bind(plugin_ns)
        .fetch_all(&state.db.pool)
        .await
        .unwrap_or_default();
    rows.into_iter().map(|(id,)| id).collect()
}

/// 将 List 请求的 Filter.GroupIds 收窄为当前用户拥有的组（与已有 GroupIds 取交集）
fn narrow_list_filter_group_ids(body: &mut serde_json::Value, owned_groups: &HashSet<String>) {
    if owned_groups.is_empty() {
        return;
    }
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    let filter = obj
        .entry("Filter".to_string())
        .or_insert_with(|| serde_json::json!({}));
    let Some(fobj) = filter.as_object_mut() else {
        return;
    };

    let narrowed: Vec<serde_json::Value> =
        if let Some(existing) = fobj.get("GroupIds").and_then(|v| v.as_array()) {
            existing
                .iter()
                .filter_map(|v| v.as_str())
                .filter(|id| owned_groups.contains(*id))
                .map(|s| serde_json::json!(s))
                .collect()
        } else {
            owned_groups.iter().map(|s| serde_json::json!(s)).collect()
        };
    fobj.insert("GroupIds".to_string(), serde_json::Value::Array(narrowed));
}

fn validate_ark_list_filter(action: &str, body: &serde_json::Value) -> AppResult<()> {
    if matches!(action, "ListAssets" | "ListAssetGroups")
        && body.get("Filter").and_then(|v| v.as_object()).is_none()
    {
        return Err(AppError::BadRequest(
            "Filter is required for ListAssets and ListAssetGroups".to_string(),
        ));
    }
    Ok(())
}

fn ark_upstream_error(error: anyhow::Error) -> AppError {
    if let Some(error) = error.downcast_ref::<crate::services::volcengine::VolcHttpError>() {
        return AppError::UpstreamHttpError(error.status, error.body.clone(), None);
    }
    if let Some(error) =
        error.downcast_ref::<crate::services::upstream_asset_client::UpstreamAssetHttpError>()
    {
        return AppError::UpstreamHttpError(error.status, error.body.clone(), None);
    }
    AppError::UpstreamError(error.to_string())
}

fn filter_ark_list_result(res: &mut serde_json::Value, owned: &HashSet<String>) {
    let Some(result) = res.get_mut("Result") else {
        return;
    };
    for key in ["Items", "Assets", "AssetGroups"] {
        let Some((before, after)) = result
            .get_mut(key)
            .and_then(|v| v.as_array_mut())
            .map(|arr| {
                let before = arr.len() as i64;
                arr.retain(|item| {
                    item.get("Id")
                        .and_then(|v| v.as_str())
                        .is_some_and(|id| owned.contains(id))
                });
                (before, arr.len() as i64)
            })
        else {
            continue;
        };
        // 火山原生口径：上游给了 TotalCount 才按过滤条数修正，游标分页不凭空补字段
        let removed = before - after;
        let upstream_total = result.get("TotalCount").and_then(|v| v.as_i64());
        if let Some(total) = upstream_total {
            if let Some(obj) = result.as_object_mut() {
                obj.insert(
                    "TotalCount".to_string(),
                    serde_json::json!(total.saturating_sub(removed).max(0)),
                );
            }
        }
        return;
    }
}

/// 构造空的 List 成功响应（用户无本地归属时短路，避免泄露全量）
/// 分页字段对齐火山：页码请求回显 PageNumber/PageSize + TotalCount，游标请求只回 Items
fn empty_ark_list_response(
    action: &str,
    version: &str,
    region: &str,
    req: Option<&serde_json::Value>,
) -> Response {
    let mut result = serde_json::Map::new();
    result.insert("Items".to_string(), serde_json::json!([]));
    if req.is_some_and(|r| r.get("PageNumber").is_some() || r.get("PageSize").is_some()) {
        let req = req.unwrap();
        for key in ["PageNumber", "PageSize"] {
            if let Some(v) = req.get(key) {
                result.insert(key.to_string(), v.clone());
            }
        }
        result.insert("TotalCount".to_string(), serde_json::json!(0));
    }
    let body = serde_json::json!({
        "ResponseMetadata": {
            "Action": action,
            "Version": version,
            "Service": "ark",
            "Region": region,
        },
        "Result": serde_json::Value::Object(result),
    });
    Response::builder()
        .header("Content-Type", "application/json")
        .body(axum::body::Body::from(body.to_string()))
        .unwrap()
}

/// 校验资源归属；无任何本地记录时补录当前用户（兼容历史 API 数据）
async fn ensure_ark_owned_or_claim(
    state: &AppState,
    kind: &str, // "asset" | "group"
    id: &str,
    user_id: &str,
    plugin_ns: &str,
) -> AppResult<()> {
    match kind {
        "asset" => record_ark_asset(&state.db, user_id, "unknown", "", id, plugin_ns).await,
        _ => record_ark_asset_group(&state.db, user_id, id, "历史数据", None, plugin_ns).await,
    }
}

async fn record_ark_asset(
    db: &crate::db::Database,
    user_id: &str,
    asset_type: &str,
    file_url: &str,
    asset_id: &str,
    plugin_ns: &str,
) -> AppResult<()> {
    if asset_id.is_empty() {
        return Err(AppError::Internal("上游创建素材成功但未返回素材 ID".into()));
    }
    let file_name = file_url.rsplit('/').next().unwrap_or("unknown").to_string();
    sqlx::query(&db.format_query(
        "INSERT INTO plugin_assets (user_id, asset_type, source, status, file_name, file_url, asset_id, category, plugin_ns) \
         VALUES (?, ?, 'api_proxy', 'approved', ?, ?, ?, 'API素材', ?) \
         ON CONFLICT (plugin_ns, asset_id) DO NOTHING"
    ))
    .bind(user_id)
    .bind(asset_type)
    .bind(&file_name)
    .bind(file_url)
    .bind(asset_id)
    .bind(plugin_ns)
    .execute(&db.pool)
    .await
    .map_err(|e| AppError::Internal(format!("写入素材归属失败: {e}")))?;

    let owner: Option<String> = sqlx::query_scalar(
        &db.format_query("SELECT user_id FROM plugin_assets WHERE asset_id = ? AND plugin_ns = ?"),
    )
    .bind(asset_id)
    .bind(plugin_ns)
    .fetch_optional(&db.pool)
    .await
    .map_err(|e| AppError::Internal(format!("查询素材归属失败: {e}")))?;
    match owner.as_deref() {
        Some(owner) if owner == user_id => Ok(()),
        Some(_) => Err(AppError::Forbidden(
            "无权操作此素材，仅可操作自己创建的素材".into(),
        )),
        None => Err(AppError::Internal("素材归属写入后未查询到记录".into())),
    }
}

async fn record_ark_asset_group(
    db: &crate::db::Database,
    user_id: &str,
    group_id: &str,
    name: &str,
    description: Option<&str>,
    plugin_ns: &str,
) -> AppResult<()> {
    if group_id.is_empty() {
        return Err(AppError::Internal(
            "上游创建素材组成功但未返回素材组 ID".into(),
        ));
    }
    sqlx::query(&db.format_query(
        "INSERT INTO plugin_asset_groups (user_id, group_id, name, description, plugin_ns) \
         VALUES (?, ?, ?, ?, ?) ON CONFLICT (plugin_ns, group_id) DO NOTHING",
    ))
    .bind(user_id)
    .bind(group_id)
    .bind(name)
    .bind(description)
    .bind(plugin_ns)
    .execute(&db.pool)
    .await
    .map_err(|e| AppError::Internal(format!("写入素材组归属失败: {e}")))?;

    let owner: Option<String> = sqlx::query_scalar(&db.format_query(
        "SELECT user_id FROM plugin_asset_groups WHERE group_id = ? AND plugin_ns = ?",
    ))
    .bind(group_id)
    .bind(plugin_ns)
    .fetch_optional(&db.pool)
    .await
    .map_err(|e| AppError::Internal(format!("查询素材组归属失败: {e}")))?;
    match owner.as_deref() {
        Some(owner) if owner == user_id => Ok(()),
        Some(_) => Err(AppError::Forbidden(
            "无权操作此素材组，仅可操作自己创建的素材组".into(),
        )),
        None => Err(AppError::Internal("素材组归属写入后未查询到记录".into())),
    }
}

/// 等级 → 绑定 精确映射（绑定与其上游凭证均须启用）。开关关闭时是唯一路由依据；
/// 开关打开后降级为「分组候选歧义时的消歧器」与「分组推不出时的回落」。
async fn level_binding_id(state: &AppState, lid: i64) -> Result<Option<i64>, AppError> {
    let sql = state.db.format_query(
        "SELECT l.binding_id FROM asset_binding_levels l \
         JOIN upstream_asset_bindings b ON b.id = l.binding_id \
         LEFT JOIN channel_configs c ON c.id = b.channel_config_id \
         WHERE l.level_id = ? AND b.is_active = 1 AND COALESCE(c.status, 1) = 1 \
         ORDER BY l.binding_id LIMIT 1",
    );
    sqlx::query_scalar(&sql)
        .bind(lid)
        .fetch_optional(&state.db.pool)
        .await
        .map_err(|e| AppError::Internal(format!("查询等级素材映射失败: {e}")))
}

/// 素材透传绑定解析。
///
/// 灰度开关 `relay_settings.asset_route_by_group` 打开后按三级解析：
/// 1. 分组推导：等级可达分组 → 分组凭证(`preset_id`) → 绑定，唯一命中即用；
/// 2. 多候选：先试等级映射能否在候选中消歧，消不掉就报错并列出候选（绝不按 id/priority 猜一家）；
/// 3. 推不出：回落等级映射，行为与开关关闭时逐字一致。
/// 开关关闭：只认等级 → `asset_binding_levels` 精确映射（改造前行为）。
///
/// 命中且绑定与其上游渠道均启用 → `Ok(Some(binding_id))`；
/// 平台一条绑定都没配 → `Ok(None)`，回落商业插件分支保持旧行为；
/// 有绑定但当前用户等级未被覆盖 → 明确 400，不做任何静默兜底。
///
/// 历史上这里还有两级兜底，均已移除：
/// - `is_default = 1` 的默认绑定：会让未映射等级的用户静默走到某一条上游，
///   界面无任何异常表征，只能靠上游账单反查；
/// - `channels` 的 user_groups/priority 兼容层：与等级映射语义重叠，且
///   `ORDER BY id LIMIT 1` 使同渠道多绑定只命中最小 id、无绑定渠道会被自动
///   INSERT 出一条绑定（可能给纯文本 LLM 网关凭空造出素材上游）。
///   本次重新引入 channels 是把它当**推导键**（凭证同源）而非兜底排序，语义不同。
async fn resolve_asset_binding(state: &AppState, user_id: &str) -> Result<Option<i64>, AppError> {
    #[derive(sqlx::FromRow)]
    struct UserGroupRow {
        user_group: String,
        level_id: Option<i64>,
    }
    let ug = sqlx::query_as::<_, UserGroupRow>(&state.db.format_query(
        "SELECT u.user_group, ul.id AS level_id FROM users u \
         LEFT JOIN user_levels ul ON u.user_group = ul.group_key WHERE u.id = ?",
    ))
    .bind(user_id)
    .fetch_optional(&state.db.pool)
    .await
    .map_err(|e| AppError::Internal(format!("查询用户分组失败: {e}")))?;
    let Some(ug) = ug else {
        return Ok(None);
    };
    let level_id_str = ug.level_id.unwrap_or_default().to_string();

    // ── 分组推导（灰度）──
    if crate::relay::asset_route::by_group_enabled(&state.db).await {
        // 等级键：group_key 与等级 id 字符串都参与匹配，口径与 relay::router 选渠一致
        let mut keys = vec![ug.user_group.clone()];
        if let Some(lid) = ug.level_id {
            keys.push(lid.to_string());
        }
        use crate::relay::asset_route::Outcome;
        match crate::relay::asset_route::resolve_by_group(&state.db, &keys).await? {
            Outcome::Hit(c) => {
                tracing::info!(
                    "[UarRoute] 分组推导命中 用户={} 分组={} 等级={} 渠道#{} 绑定#{}",
                    user_id,
                    ug.user_group,
                    level_id_str,
                    c.channel_id,
                    c.binding_id
                );
                return Ok(Some(c.binding_id));
            }
            Outcome::Ambiguous(cands) => {
                // 等级映射落在候选集内才算消歧成功；否则报错让人去改配置
                if let Some(lid) = ug.level_id {
                    if let Some(bid) = level_binding_id(state, lid).await? {
                        if cands.iter().any(|c| c.binding_id == bid) {
                            tracing::warn!(
                                "[UarRoute] 分组候选歧义已由等级映射消歧 用户={} 等级#{} 绑定#{} 候选={}",
                                user_id,
                                lid,
                                bid,
                                crate::relay::asset_route::describe(&cands)
                            );
                            return Ok(Some(bid));
                        }
                    }
                }
                tracing::warn!(
                    "[UarRoute] 分组候选歧义 用户={} 分组={} 等级={} 候选={}",
                    user_id,
                    ug.user_group,
                    level_id_str,
                    crate::relay::asset_route::describe(&cands)
                );
                return Err(AppError::BadRequest(format!(
                    "当前用户的素材上游存在多个候选，无法确定使用哪一个：{}；请为等级「{}」只保留一个带素材绑定的渠道分组",
                    crate::relay::asset_route::describe(&cands),
                    ug.user_group
                )));
            }
            Outcome::Empty => {
                // 不直接 400：存量部署可能只配了等级映射、分组侧没挂素材凭证
                tracing::debug!(
                    "[UarRoute] 分组推导无候选，回落等级映射 用户={} 分组={}",
                    user_id,
                    ug.user_group
                );
            }
        }
    }

    // ── 等级 → 绑定 精确映射（开关关闭时是唯一路径；开关打开时是回落与消歧通道）──
    if let Some(lid) = ug.level_id {
        if let Some(bid) = level_binding_id(state, lid).await? {
            tracing::info!(
                "[UarRoute] 等级映射命中 用户={} 分组={} 等级#{} 绑定#{}",
                user_id,
                ug.user_group,
                lid,
                bid
            );
            return Ok(Some(bid));
        }
    }

    // ── 二级：区分「平台未启用素材透传」与「等级未被映射覆盖」──
    let total: i64 = sqlx::query_scalar(
        &state
            .db
            .format_query("SELECT COUNT(*) FROM upstream_asset_bindings"),
    )
    .fetch_one(&state.db.pool)
    .await
    .unwrap_or(0);
    if total == 0 {
        // 全库无绑定 = 平台未使用素材透传，回落原有分支（商业插件路径）保持旧行为
        return Ok(None);
    }
    tracing::warn!(
        "[UarRoute] 未解析到素材上游 用户={} 分组={} 等级={} 库内绑定数={}",
        user_id,
        ug.user_group,
        level_id_str,
        total
    );
    Err(AppError::BadRequest(
        "当前用户未匹配到素材上游：请确认该用户已归属某个用户等级，且管理员已在【渠道管理 → 上游素材绑定】中为该等级指定绑定".into(),
    ))
}

pub async fn ark_asset_proxy(
    State(state): State<Arc<AppState>>,
    Extension(token): Extension<ApiToken>,
    Query(params): Query<HashMap<String, String>>,
    Json(mut body): Json<serde_json::Value>,
) -> AppResult<Response> {
    // 上游素材透传路由：开关打开时先按渠道分组推导，再回落用户等级映射；解析失败直接报错（无静默兜底）。
    // 仅当平台一条绑定都没配时返回 None，回落下方商业插件分支保持旧行为。
    // ns 参数不再参与路由判定（已废弃的 ns=uar:<绑定ID> 显式入口已移除），
    // 仅在商业分支中作为插件命名空间使用（asset_manager / asset_manager_intl，火山官方取值）。
    if let Some(binding_id) = resolve_asset_binding(&state, &token.user_id).await? {
        return ark_asset_upstream_passthrough(&state, &token, &params, body, binding_id).await;
    }
    #[cfg(feature = "commercial_plugins")]
    {
        // 1. 获取 Action (兼容 Action/action 和 Version/version)
        let action = params
            .get("Action")
            .or_else(|| params.get("action"))
            .cloned()
            .unwrap_or_default();
        let version = params
            .get("Version")
            .or_else(|| params.get("version"))
            .cloned()
            .unwrap_or_else(|| "2024-01-01".to_string());

        // 通过 ns 参数指定插件命名空间，默认 asset_manager（国内版）
        let plugin_ns = params
            .get("ns")
            .map(|s| s.as_str())
            .filter(|s| *s == "asset_manager" || *s == "asset_manager_intl")
            .unwrap_or("asset_manager");

        // 2. 白名单检查
        if !ARK_ASSET_ACTIONS.contains(&action.as_str()) {
            return Err(AppError::BadRequest(format!(
                "Unsupported Ark Asset Action: {}",
                action
            )));
        }
        validate_ark_list_filter(&action, &body)?;

        // 3. 用户及插件等级权限检查
        let user: crate::models::User = sqlx::query_as(&state.db.format_query("SELECT u.*, ul.name as level_name, ul.id as level_id FROM users u LEFT JOIN user_levels ul ON u.user_group = ul.group_key WHERE u.id = ?"))
        .bind(&token.user_id)
        .fetch_optional(&state.db.pool)
        .await?
        .ok_or_else(|| AppError::Unauthorized)?;

        if user.role != "admin" {
            // 检查目标插件是否开启并授权当前用户等级
            let plugin_info: Option<(i64, String)> = sqlx::query_as(&state.db.format_query(
                "SELECT is_enabled, allowed_levels FROM plugins WHERE name = ? AND is_enabled = 1",
            ))
            .bind(plugin_ns)
            .fetch_optional(&state.db.pool)
            .await?;

            if plugin_info.is_none() {
                return Err(AppError::Forbidden(format!(
                    "素材资产管理插件({})未安装或未启用",
                    plugin_ns
                )));
            }

            if let Some((_, ref allowed_levels)) = plugin_info {
                if allowed_levels != "all" {
                    let allowed: Vec<&str> = allowed_levels.split(',').collect();
                    let level_id_str = user.level_id.unwrap_or(0).to_string();
                    if !allowed.contains(&user.user_group.as_str())
                        && !allowed.contains(&level_id_str.as_str())
                    {
                        return Err(AppError::Forbidden(
                            "您当前的用户等级无权使用素材资产管理功能".to_string(),
                        ));
                    }
                }
            }

            // 进一步检查 API 接口开放状态（按等级 / 按用户）
            let configs = crate::api::plugins::load_plugin_configs_pub(&state, plugin_ns)
                .await
                .unwrap_or_default();
            if !crate::api::plugins::is_asset_api_enabled(
                &configs,
                &user.id,
                &user.user_group,
                user.level_id,
            ) {
                return Err(AppError::Forbidden(
                    "您当前无权使用素材 API 接口调用".to_string(),
                ));
            }
        }

        // 4. 获取火山引擎配置（根据 plugin_ns 加载对应的凭证）
        let volc_config = crate::api::plugins::get_volc_config(&state, plugin_ns)
            .await
            .ok_or_else(|| {
                AppError::BadRequest(format!("系统未配置火山引擎素材管理凭证({})", plugin_ns))
            })?;

        // 强制设置 ProjectName 为系统配置项，覆盖用户可能传的值，确保资产数据在系统统一管理下
        if let Some(obj) = body.as_object_mut() {
            if !volc_config.project_name.is_empty() {
                obj.insert(
                    "ProjectName".to_string(),
                    serde_json::Value::String(volc_config.project_name.clone()),
                );
            } else {
                obj.insert(
                    "ProjectName".to_string(),
                    serde_json::Value::String("default".to_string()),
                );
            }
            // Create/Update Asset(Group) 的 Name 上限 64 字符
            if let Some(serde_json::Value::String(n)) = obj.get_mut("Name") {
                match action.as_str() {
                    "CreateAsset" | "UpdateAsset" => {
                        *n = crate::services::volcengine::clamp_create_asset_name(n);
                    }
                    "CreateAssetGroup" | "UpdateAssetGroup" => {
                        *n = crate::services::volcengine::clamp_ark_name(n);
                    }
                    _ => {}
                }
            }
        }

        // 预提取请求体关键字段（body 将在转发时被消费，需提前保存）
        let body_id = body
            .get("Id")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let body_group_id = body
            .get("GroupId")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let body_asset_type = body
            .get("AssetType")
            .and_then(|v| v.as_str())
            .map(|s| s.to_lowercase());
        let body_url = body
            .get("URL")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let body_name = body
            .get("Name")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let body_desc = body
            .get("Description")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        // 5. 用户归属校验 + List 预过滤准备（admin 跳过隔离）
        let mut list_owned_ids: Option<HashSet<String>> = None;
        if user.role != "admin" {
            match action.as_str() {
                "GetAsset" | "UpdateAsset" | "DeleteAsset" => {
                    let id = body_id
                        .as_deref()
                        .ok_or_else(|| AppError::BadRequest("缺少必需参数 Id".into()))?;
                    ensure_ark_owned_or_claim(&state, "asset", id, &token.user_id, plugin_ns)
                        .await?;
                }
                "GetAssetGroup" | "UpdateAssetGroup" | "DeleteAssetGroup" => {
                    let id = body_id
                        .as_deref()
                        .ok_or_else(|| AppError::BadRequest("缺少必需参数 Id".into()))?;
                    ensure_ark_owned_or_claim(&state, "group", id, &token.user_id, plugin_ns)
                        .await?;
                }
                "CreateAsset" => {
                    // 只能写入自己拥有的素材组
                    let gid = body_group_id
                        .as_deref()
                        .ok_or_else(|| AppError::BadRequest("缺少必需参数 GroupId".into()))?;
                    ensure_ark_owned_or_claim(&state, "group", gid, &token.user_id, plugin_ns)
                        .await?;
                }
                "ListAssets" => {
                    let owned_assets = load_owned_ark_ids(
                        &state,
                        "plugin_assets",
                        "asset_id",
                        &token.user_id,
                        plugin_ns,
                    )
                    .await;
                    if owned_assets.is_empty() {
                        return Ok(empty_ark_list_response(
                            &action,
                            &version,
                            &volc_config.region,
                            Some(&body),
                        ));
                    }
                    let owned_groups = load_owned_ark_ids(
                        &state,
                        "plugin_asset_groups",
                        "group_id",
                        &token.user_id,
                        plugin_ns,
                    )
                    .await;
                    narrow_list_filter_group_ids(&mut body, &owned_groups);
                    list_owned_ids = Some(owned_assets);
                }
                "ListAssetGroups" => {
                    let owned_groups = load_owned_ark_ids(
                        &state,
                        "plugin_asset_groups",
                        "group_id",
                        &token.user_id,
                        plugin_ns,
                    )
                    .await;
                    if owned_groups.is_empty() {
                        return Ok(empty_ark_list_response(
                            &action,
                            &version,
                            &volc_config.region,
                            Some(&body),
                        ));
                    }
                    list_owned_ids = Some(owned_groups);
                }
                _ => {}
            }
        }

        let region = volc_config.region.clone();
        let client = crate::services::volcengine::VolcClient::new(volc_config)
            .with_logger(state.db.clone(), token.user_id.clone())
            .with_source("api_proxy")
            .with_plugin_name(plugin_ns);

        // 6. 转发请求并处理响应
        match client
            .call_api::<_, serde_json::Value>("ark", &region, &action, &version, body)
            .await
        {
            Ok(mut res) => {
                // List：按本地归属过滤，防止共享 ProjectName 下泄露他人素材
                if let Some(ref owned) = list_owned_ids {
                    filter_ark_list_result(&mut res, owned);
                }

                let res_bytes = serde_json::to_vec(&res).unwrap_or_default();

                // Create 必须同步落本地归属，否则上游成功后列表仍可能为空。
                match action.as_str() {
                    "CreateAsset" => {
                        let aid = res
                            .pointer("/Result/Id")
                            .and_then(|v| v.as_str())
                            .ok_or_else(|| {
                                AppError::Internal("上游创建素材成功但未返回素材 ID".into())
                            })?;
                        let at = body_asset_type.unwrap_or_else(|| "image".to_string());
                        let url = body_url.unwrap_or_default();
                        record_ark_asset(&state.db, &token.user_id, &at, &url, aid, plugin_ns)
                            .await?;
                    }
                    "CreateAssetGroup" => {
                        let gid = res
                            .pointer("/Result/Id")
                            .and_then(|v| v.as_str())
                            .ok_or_else(|| {
                                AppError::Internal("上游创建素材组成功但未返回素材组 ID".into())
                            })?;
                        let name = body_name.unwrap_or_else(|| "未命名".to_string());
                        record_ark_asset_group(
                            &state.db,
                            &token.user_id,
                            gid,
                            &name,
                            body_desc.as_deref(),
                            plugin_ns,
                        )
                        .await?;
                    }
                    "DeleteAsset" => {
                        if let Some(ref id) = body_id {
                            let s = state.clone();
                            let id = id.clone();
                            let uid = token.user_id.clone();
                            let ns = plugin_ns.to_string();
                            tokio::spawn(async move {
                                let _ = sqlx::query(&s.db.format_query(
                                "DELETE FROM plugin_assets WHERE asset_id = ? AND user_id = ? AND plugin_ns = ? AND source = 'api_proxy'"
                            ))
                            .bind(&id).bind(&uid).bind(&ns)
                            .execute(&s.db.pool).await;
                            });
                        }
                    }
                    "DeleteAssetGroup" => {
                        if let Some(ref id) = body_id {
                            let s = state.clone();
                            let id = id.clone();
                            let uid = token.user_id.clone();
                            let ns = plugin_ns.to_string();
                            tokio::spawn(async move {
                                let _ = sqlx::query(&s.db.format_query(
                                "DELETE FROM plugin_asset_groups WHERE group_id = ? AND user_id = ? AND plugin_ns = ?"
                            ))
                            .bind(&id).bind(&uid).bind(&ns)
                            .execute(&s.db.pool).await;
                            });
                        }
                    }
                    _ => {}
                }

                Ok(Response::builder()
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(res_bytes))
                    .unwrap())
            }
            Err(e) => {
                tracing::error!(
                    "[ArkAssetProxy] {} 失败 命名空间={}: {}",
                    action,
                    plugin_ns,
                    e
                );
                Err(ark_upstream_error(e))
            }
        }
    }
    #[cfg(not(feature = "commercial_plugins"))]
    {
        let _ = state;
        let _ = token;
        let _ = params;
        let _ = body;
        Err(AppError::Forbidden("素材资产管理插件未安装".to_string()))
    }
}

// ═══════════════════════════════════════════════════════════════
//  ark_asset_proxy 上游素材透传分支（按用户等级映射解析绑定）
//  Bearer 透传到上游渠道素材接口（协议与火山官方 Assets API 一致），
//  不使用火山 AK/SK 签名；凭证从 upstream_asset_bindings + channel_configs
//  实时读库，换上游只需改库，无需重启。用户隔离/归属/日志复用现有体系。
// ═══════════════════════════════════════════════════════════════

/// 上游透传分支：经 upstream_asset_client Bearer 转发，复用现有用户隔离与归属记录体系。
/// 命名空间为 `uar:{绑定ID}`，与 asset_convert 的绑定隔离机制一致。
async fn ark_asset_upstream_passthrough(
    state: &Arc<AppState>,
    token: &ApiToken,
    params: &HashMap<String, String>,
    mut body: serde_json::Value,
    binding_id: i64,
) -> AppResult<Response> {
    use crate::services::upstream_asset_client as uac;

    // 1. 获取 Action/Version（兼容 Action/action 和 Version/version）
    let action = params
        .get("Action")
        .or_else(|| params.get("action"))
        .cloned()
        .unwrap_or_default();
    let version = params
        .get("Version")
        .or_else(|| params.get("version"))
        .cloned()
        .unwrap_or_else(|| "2024-01-01".to_string());
    let plugin_ns = uac::binding_ns(binding_id);
    validate_ark_list_filter(&action, &body)?;

    // 2. 白名单检查（素材动作 + 透传专属动作；专属动作仅透传转发，商业签名分支不识别）
    if !ARK_ASSET_ACTIONS.contains(&action.as_str())
        && !ARK_PASSTHROUGH_EXTRA_ACTIONS.contains(&action.as_str())
    {
        return Err(AppError::BadRequest(format!(
            "Unsupported Ark Asset Action: {}",
            action
        )));
    }

    // 3. 用户及插件等级权限检查（以 upstream_asset_relay 插件为闸门）
    let user: crate::models::User = sqlx::query_as(&state.db.format_query("SELECT u.*, ul.name as level_name, ul.id as level_id FROM users u LEFT JOIN user_levels ul ON u.user_group = ul.group_key WHERE u.id = ?"))
        .bind(&token.user_id)
        .fetch_optional(&state.db.pool)
        .await?
        .ok_or_else(|| AppError::Unauthorized)?;

    if user.role != "admin" {
        let plugin_info: Option<(i64, String)> = sqlx::query_as(&state.db.format_query(
            "SELECT is_enabled, allowed_levels FROM plugins WHERE name = ? AND is_enabled = 1",
        ))
        .bind(uac::PLUGIN_NAME)
        .fetch_optional(&state.db.pool)
        .await?;

        let Some((_, allowed_levels)) = plugin_info else {
            return Err(AppError::Forbidden(
                "上游素材透传插件(upstream_asset_relay)未安装或未启用".to_string(),
            ));
        };
        if allowed_levels != "all" {
            let allowed: Vec<&str> = allowed_levels.split(',').collect();
            let level_id_str = user.level_id.unwrap_or(0).to_string();
            if !allowed.contains(&user.user_group.as_str())
                && !allowed.contains(&level_id_str.as_str())
            {
                return Err(AppError::Forbidden(
                    "您当前的用户等级无权使用上游素材透传功能".to_string(),
                ));
            }
        }
    }

    // 4. 加载绑定凭证（upstream_asset_bindings JOIN channel_configs，实时读库）
    let creds = uac::load_binding_endpoints(&state.db, &[binding_id]).await;
    let Some(be) = creds.get(&binding_id).cloned() else {
        return Err(AppError::BadRequest(format!(
            "上游素材绑定#{} 不存在或渠道凭证不可用（渠道未启用/缺少 base_url 或对应鉴权模式的凭证）",
            binding_id
        )));
    };
    let endpoint_base = be.endpoint;
    let auth = be.auth;
    let api_key = auth.api_key.clone();

    // 请求体预处理：Name 长度限制（与火山官方约束一致）；
    // 透传模式不强制注入 ProjectName（无系统火山配置项），由用户按官方文档自传，其余字段原样透传
    if let Some(obj) = body.as_object_mut() {
        if let Some(serde_json::Value::String(n)) = obj.get_mut("Name") {
            match action.as_str() {
                "CreateAsset" | "UpdateAsset" => {
                    *n = crate::services::volcengine::clamp_create_asset_name(n);
                }
                "CreateAssetGroup" | "UpdateAssetGroup" => {
                    *n = crate::services::volcengine::clamp_ark_name(n);
                }
                _ => {}
            }
        }
    }

    // 预提取请求体关键字段（body 将在转发时被消费，需提前保存）
    let body_id = body
        .get("Id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let body_group_id = body
        .get("GroupId")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let body_asset_type = body
        .get("AssetType")
        .and_then(|v| v.as_str())
        .map(|s| s.to_lowercase());
    let body_url = body
        .get("URL")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let body_name = body
        .get("Name")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let body_desc = body
        .get("Description")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    // 5. 用户归属校验 + List 预过滤准备（admin 跳过隔离）
    let mut list_owned_ids: Option<HashSet<String>> = None;
    if user.role != "admin" {
        match action.as_str() {
            "GetAsset" | "UpdateAsset" | "DeleteAsset" => {
                let id = body_id
                    .as_deref()
                    .ok_or_else(|| AppError::BadRequest("缺少必需参数 Id".into()))?;
                ensure_ark_owned_or_claim(state, "asset", id, &token.user_id, &plugin_ns).await?;
            }
            "GetAssetGroup" | "UpdateAssetGroup" | "DeleteAssetGroup" => {
                let id = body_id
                    .as_deref()
                    .ok_or_else(|| AppError::BadRequest("缺少必需参数 Id".into()))?;
                ensure_ark_owned_or_claim(state, "group", id, &token.user_id, &plugin_ns).await?;
            }
            "CreateAsset" => {
                // 只能写入自己拥有的素材组
                let gid = body_group_id
                    .as_deref()
                    .ok_or_else(|| AppError::BadRequest("缺少必需参数 GroupId".into()))?;
                ensure_ark_owned_or_claim(state, "group", gid, &token.user_id, &plugin_ns).await?;
            }
            "ListAssets" => {
                let owned_assets = load_owned_ark_ids(
                    state,
                    "plugin_assets",
                    "asset_id",
                    &token.user_id,
                    &plugin_ns,
                )
                .await;
                if owned_assets.is_empty() {
                    return Ok(empty_ark_list_response(
                        &action,
                        &version,
                        "cn-north-1",
                        Some(&body),
                    ));
                }
                let owned_groups = load_owned_ark_ids(
                    state,
                    "plugin_asset_groups",
                    "group_id",
                    &token.user_id,
                    &plugin_ns,
                )
                .await;
                narrow_list_filter_group_ids(&mut body, &owned_groups);
                list_owned_ids = Some(owned_assets);
            }
            "ListAssetGroups" => {
                let owned_groups = load_owned_ark_ids(
                    state,
                    "plugin_asset_groups",
                    "group_id",
                    &token.user_id,
                    &plugin_ns,
                )
                .await;
                if owned_groups.is_empty() {
                    return Ok(empty_ark_list_response(
                        &action,
                        &version,
                        "cn-north-1",
                        Some(&body),
                    ));
                }
                list_owned_ids = Some(owned_groups);
            }
            _ => {}
        }
    }

    // 6. 转发：绑定配置了 asset_api_profile 时走描述符双向适配分支（入口把火山请求转上游格式、
    //    出口把上游响应包回火山信封），上方归属校验与下方 List 过滤/后置记录零改动复用；否则原火山透传。
    //    inject_only/redact_response 为纯注入模式：不改分支（仍火山直透），仅覆盖请求体字段/脱敏响应字段。
    let profile = uac::load_binding_profile(&state.db, binding_id).await;
    if let Some(p) = profile.as_ref() {
        p.apply_inject_only(&action, &mut body);
    }
    let mut res = match profile
        .as_ref()
        .filter(|p| p.has_dispatch())
    {
        Some(profile) => {
            use crate::relay::asset_api_profile as aap;
            if profile.is_unsupported(&action) {
                return Err(AppError::BadRequest(format!(
                    "上游绑定#{} 暂未接入该操作: {}",
                    binding_id, action
                )));
            }
            let Some(spec) = profile.actions.get(&action) else {
                return Err(AppError::BadRequest(format!(
                    "上游绑定#{} 协议描述符未配置该操作: {}",
                    binding_id, action
                )));
            };
            let (method, path, up_body) = aap::build_upstream_request(spec, &body);
            let ctx = uac::UpstreamCallCtx {
                http: &state.http_client,
                db: &state.db,
                user_id: &token.user_id,
                plugin_name: &plugin_ns,
                endpoint_base: &endpoint_base,
                api_key: &api_key,
                auth: Some(&auth),
            };
            match uac::call_upstream_http(&ctx, method, &path, up_body.as_ref()).await {
                Ok(v) => match aap::transform_response(spec, &action, &version, &v, &body) {
                    Ok(envelope) => envelope,
                    Err(msg) => {
                        tracing::error!(
                            "[ArkAssetPassthrough] {} 上游业务错误 绑定#{}: {}",
                            action,
                            binding_id,
                            msg
                        );
                        return Err(AppError::UpstreamError(msg));
                    }
                },
                Err(e) => {
                    tracing::error!(
                        "[ArkAssetPassthrough] {} 描述符调用失败 绑定#{}: {}",
                        action,
                        binding_id,
                        e
                    );
                    return Err(ark_upstream_error(e));
                }
            }
        }
        None => {
            // Bearer 透传转发（Action/Version 查询参数 + JSON body，与火山官方协议一致，带完整日志）
            let ctx = uac::UpstreamCallCtx {
                http: &state.http_client,
                db: &state.db,
                user_id: &token.user_id,
                plugin_name: &plugin_ns,
                endpoint_base: &endpoint_base,
                api_key: &api_key,
                auth: Some(&auth),
            };
            match uac::call_action_logged(&ctx, &action, &body).await {
                Ok(v) => v,
                Err(e) => {
                    tracing::error!(
                        "[ArkAssetPassthrough] {} 失败 绑定#{}: {}",
                        action,
                        binding_id,
                        e
                    );
                    return Err(ark_upstream_error(e));
                }
            }
        }
    };
    if let Some(p) = profile.as_ref() {
        p.apply_redact(&mut res);
    }

    // List：按本地归属过滤，防止泄露他人素材（与火山签名分支同策略）
    if let Some(ref owned) = list_owned_ids {
        filter_ark_list_result(&mut res, owned);
    }

    let res_bytes = serde_json::to_vec(&res).unwrap_or_default();

    // Create 必须同步落本地归属，否则上游成功后列表仍可能为空。
    match action.as_str() {
        "CreateAsset" => {
            let aid = res
                .pointer("/Result/Id")
                .and_then(|v| v.as_str())
                .ok_or_else(|| AppError::Internal("上游创建素材成功但未返回素材 ID".into()))?;
            let at = body_asset_type.unwrap_or_else(|| "image".to_string());
            let url = body_url.unwrap_or_default();
            record_ark_asset(&state.db, &token.user_id, &at, &url, aid, &plugin_ns).await?;
        }
        "CreateAssetGroup" => {
            let gid = res
                .pointer("/Result/Id")
                .and_then(|v| v.as_str())
                .ok_or_else(|| AppError::Internal("上游创建素材组成功但未返回素材组 ID".into()))?;
            let name = body_name.unwrap_or_else(|| "未命名".to_string());
            record_ark_asset_group(
                &state.db,
                &token.user_id,
                gid,
                &name,
                body_desc.as_deref(),
                &plugin_ns,
            )
            .await?;
        }
        "DeleteAsset" => {
            if let Some(ref id) = body_id {
                let s = state.clone();
                let id = id.clone();
                let uid = token.user_id.clone();
                let ns = plugin_ns.clone();
                tokio::spawn(async move {
                    let _ = sqlx::query(&s.db.format_query(
                        "DELETE FROM plugin_assets WHERE asset_id = ? AND user_id = ? AND plugin_ns = ? AND source = 'api_proxy'"
                    ))
                    .bind(&id).bind(&uid).bind(&ns)
                    .execute(&s.db.pool).await;
                });
            }
        }
        "DeleteAssetGroup" => {
            if let Some(ref id) = body_id {
                let s = state.clone();
                let id = id.clone();
                let uid = token.user_id.clone();
                let ns = plugin_ns.clone();
                tokio::spawn(async move {
                    let _ = sqlx::query(&s.db.format_query(
                        "DELETE FROM plugin_asset_groups WHERE group_id = ? AND user_id = ? AND plugin_ns = ?"
                    ))
                    .bind(&id).bind(&uid).bind(&ns)
                    .execute(&s.db.pool).await;
                });
            }
        }
        "GetVisualValidateResult" => {
            // 真人认证成功时上游隐式创建素材组：补录本地组归属，
            // 否则后续 CreateAsset 归属校验会判该组"无主"而拦截（火山信封响应无 status 字段时不受影响）
            if res.pointer("/Result/status").and_then(|v| v.as_str()) == Some("succeeded") {
                if let Some(gid) = res
                    .pointer("/Result/group_id")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                {
                    let s = state.clone();
                    let uid = token.user_id.clone();
                    let gid = gid.to_string();
                    let ns = plugin_ns.clone();
                    tokio::spawn(async move {
                        let _ = sqlx::query(&s.db.format_query(
                            "INSERT INTO plugin_asset_groups (user_id, group_id, name, plugin_ns) VALUES (?, ?, '真人认证组', ?) \
                             ON CONFLICT (plugin_ns, group_id) DO NOTHING"
                        ))
                        .bind(&uid).bind(&gid).bind(&ns)
                        .execute(&s.db.pool).await;
                    });
                }
            }
        }
        _ => {}
    }

    Ok(Response::builder()
        .header("Content-Type", "application/json")
        .body(axum::body::Body::from(res_bytes))
        .unwrap())
}

// ═══════════════════════════════════════════════════════════════
//  Volcengine: DELETE /api/v3/contents/generations/tasks/{task_id}
//  取消/删除火山方舟视频生成任务（用户级鉴权隔离）
// ═══════════════════════════════════════════════════════════════

/// DELETE /api/v3/contents/generations/tasks/{task_id}
/// 通过 api_key_middleware 鉴权后，校验 task_id 归属当前用户，转发 DELETE 到上游火山方舟。
/// 若任务处于冻结状态（pending），成功取消后自动退还预扣费。
pub async fn volcengine_task_cancel(
    State(state): State<Arc<AppState>>,
    Extension(token): Extension<ApiToken>,
    Path(task_id): Path<String>,
) -> AppResult<Response> {
    // 1. 从 logs 表查找任务记录，同时校验归属当前用户（含 channel_config_id 供 HA 子配还原）
    let log_row: Option<(i64, i64, Option<String>, String, Option<i32>)> =
        sqlx::query_as(&state.db.format_query(
            "SELECT id, channel_id, billing_detail, COALESCE(endpoint, ''), channel_config_id \
             FROM logs WHERE task_id = ? AND user_id = ? \
             ORDER BY id DESC LIMIT 1",
        ))
        .bind(&task_id)
        .bind(&token.user_id)
        .fetch_optional(&state.db.pool)
        .await?;

    let (log_id, channel_id, billing_detail, endpoint, log_cfg_id) = match log_row {
        Some(r) => r,
        None => {
            return Err(AppError::Forbidden(
                "无权操作此任务或任务不存在".to_string(),
            ))
        }
    };

    // 2. 校验是否为火山方舟视频任务（endpoint 含火山原生路径标识）
    if !endpoint.contains("contents/generations") {
        return Err(AppError::BadRequest(
            "此任务不支持取消操作，仅火山方舟视频任务可取消".to_string(),
        ));
    }

    // 3. 与选渠/轮询同源水合（channel_config_id 还原 HA 子配）
    let channel = super::router::fetch_channel(&state, channel_id, log_cfg_id)
        .await?
        .ok_or_else(|| AppError::BadRequest("任务对应的渠道不存在或已被删除".to_string()))?;

    // 4. 构建上游 DELETE 请求
    let url = join_url(
        &channel.base_url,
        &format!("/api/v3/contents/generations/tasks/{}", task_id),
    );
    tracing::info!(
        "[Volcengine Cancel] 用户ID={} 任务ID={} URL={}",
        token.user_id,
        task_id,
        url
    );

    let resp = state
        .http_client
        .delete(&url)
        .header("Authorization", format!("Bearer {}", channel.api_key))
        .timeout(std::time::Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| AppError::UpstreamError(format!("请求上游失败: {}", e)))?;

    let status = resp.status().as_u16();
    if !resp.status().is_success() {
        let err_body = resp.text().await.unwrap_or_default();
        tracing::warn!(
            "[Volcengine Cancel] 上游返回错误 状态码={} 响应体={}",
            status,
            err_body
        );
        // 提取上游错误信息供用户查看
        let detail = serde_json::from_str::<serde_json::Value>(&err_body)
            .ok()
            .and_then(|v| {
                v.pointer("/error/message")
                    .or(v.get("message"))
                    .and_then(|m| m.as_str())
                    .map(|s| s.to_string())
            })
            .unwrap_or_else(|| format!("上游返回错误状态码: {}", status));
        return Err(AppError::UpstreamError(detail));
    }

    // 5. 取消成功后处理本地日志和退费
    let is_frozen = billing_detail
        .as_deref()
        .map_or(false, |d| d.contains("冻结"));
    if is_frozen {
        // 任务仍在冻结（pending）状态，执行预扣费退还
        let log_data: Option<(f64, f64, Option<i64>, Option<i64>)> =
            sqlx::query_as(&state.db.format_query(
                "SELECT cost, pre_deduct_gift, token_id, channel_id FROM logs WHERE id = ?",
            ))
            .bind(log_id)
            .fetch_optional(&state.db.pool)
            .await
            .unwrap_or(None);

        let Some((pre_deduction, pre_deduct_gift, token_id_opt, channel_id_opt)) = log_data else {
            tracing::error!("[Refund] 取消后读取凭证失败，保留原状态");
            return Ok(Response::builder().status(200).header("Content-Type","application/json")
                .body(axum::body::Body::from(serde_json::json!({"message":"上游已取消，退款状态待核实"}).to_string())).unwrap());
        };
        if !super::task::execute_refund_tx(
            &state,
            log_id,
            &token.user_id,
            token_id_opt,
            channel_id_opt,
            pre_deduction,
            pre_deduct_gift,
            "用户主动取消任务，预扣费已退回",
            499,
        )
        .await {
            return Ok(Response::builder().status(200).header("Content-Type","application/json")
                .body(axum::body::Body::from(serde_json::json!({"message":"上游已取消，退款状态待核实"}).to_string())).unwrap());
        }
        tracing::info!(
            "[Volcengine Cancel] 预扣费已退还 日志ID={} 退款金额={:.6}",
            log_id,
            pre_deduction
        );
    } else {
        // 任务已结算（succeeded/failed），仅更新日志标记
        let _ =
            sqlx::query(&state.db.format_query(
                "UPDATE logs SET error_message = '用户已删除此任务记录' WHERE id = ?",
            ))
            .bind(log_id)
            .execute(&state.db.pool)
            .await;
    }

    Ok(Response::builder()
        .status(200)
        .header("Content-Type", "application/json")
        .body(axum::body::Body::from(
            serde_json::json!({"message": "任务已取消"}).to_string(),
        ))
        .unwrap())
}

// ═══════════════════════════════════════════════════════════════
//  Volcengine: GET /api/v3/contents/generations/tasks
//  查询火山方舟视频任务列表（用户级鉴权隔离）
// ═══════════════════════════════════════════════════════════════

/// GET /api/v3/contents/generations/tasks
/// 先从 logs 表查出当前用户近 7 天的火山方舟视频 task_id，
/// 作为 filter.task_ids 附加到上游请求中，确保严格的用户隔离。
pub async fn volcengine_task_list(
    State(state): State<Arc<AppState>>,
    Extension(token): Extension<ApiToken>,
    Query(params): Query<HashMap<String, String>>,
) -> AppResult<Response> {
    // 1. 从 logs 表查出当前用户近 7 天的火山方舟视频 task_id
    // 使用 action_type = '视频' + upstream_url 含火山原生路径，严格限定火山方舟任务
    // 避免混入腾讯云等其他厂商的 task_id（它们的接口协议不同）
    let task_ids: Vec<String> = sqlx::query_scalar(&state.db.format_query(
        "SELECT DISTINCT task_id FROM logs \
             WHERE user_id = ? AND task_id IS NOT NULL AND task_id != '' \
             AND action_type = '视频' AND upstream_url LIKE '%contents/generations%' \
             AND created_at > CURRENT_TIMESTAMP - INTERVAL '7 days' \
             ORDER BY task_id DESC LIMIT 500",
    ))
    .bind(&token.user_id)
    .fetch_all(&state.db.pool)
    .await?;

    if task_ids.is_empty() {
        // 无任务记录，直接返回空列表
        return Ok(Response::builder()
            .header("Content-Type", "application/json")
            .body(axum::body::Body::from(
                serde_json::json!({
                    "items": [],
                    "total": 0,
                    "page_num": 1,
                    "page_size": 20
                })
                .to_string(),
            ))
            .unwrap());
    }

    // 2. 最近一条火山视频日志：channel_id + channel_config_id 还原 HA 子配
    let ch_row: Option<(i64, Option<i32>)> = sqlx::query_as(&state.db.format_query(
        "SELECT channel_id, channel_config_id FROM logs \
             WHERE user_id = ? AND task_id IS NOT NULL AND task_id != '' \
             AND action_type = '视频' AND upstream_url LIKE '%contents/generations%' \
             AND created_at > CURRENT_TIMESTAMP - INTERVAL '7 days' \
             ORDER BY id DESC LIMIT 1",
    ))
    .bind(&token.user_id)
    .fetch_optional(&state.db.pool)
    .await?;

    let (cid, log_cfg_id) =
        ch_row.ok_or_else(|| AppError::BadRequest("未找到可用的火山方舟视频渠道".to_string()))?;
    let channel = super::router::fetch_channel(&state, cid, log_cfg_id)
        .await?
        .ok_or_else(|| AppError::BadRequest("渠道不存在或已被删除".to_string()))?;

    // 3. 构建上游请求 URL（附加用户的 task_ids 作为过滤条件）
    let mut query_parts: Vec<String> = Vec::new();

    // 用户传入的查询参数透传（排除 task_ids，由系统控制；参数值 URL 编码防注入）
    for (k, v) in &params {
        if k != "filter.task_ids" {
            query_parts.push(format!("{}={}", k, urlencoding::encode(v)));
        }
    }

    // 注入当前用户的 task_ids（确保只能查到自己的任务）
    for tid in &task_ids {
        query_parts.push(format!("filter.task_ids={}", tid));
    }

    let qs = query_parts.join("&");
    let url = format!(
        "{}?{}",
        join_url(&channel.base_url, "/api/v3/contents/generations/tasks"),
        qs
    );
    tracing::info!(
        "[Volcengine TaskList] 用户ID={} 任务数={} URL长度={}",
        token.user_id,
        task_ids.len(),
        url.len()
    );

    // 4. 转发到上游
    let resp = state
        .http_client
        .get(&url)
        .header("Authorization", format!("Bearer {}", channel.api_key))
        .timeout(std::time::Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| AppError::UpstreamError(format!("请求上游失败: {}", e)))?;

    let upstream_hdrs = resp.headers().clone();
    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        let err_body = resp.text().await.unwrap_or_default();
        return Err(proxy::upstream_fail(status, &err_body, Some(upstream_hdrs)));
    }

    let body = resp.bytes().await.unwrap_or_default();
    Ok(upstream_headers::json_with_upstream_headers(
        &upstream_hdrs,
        body,
    ))
}

#[cfg(test)]
mod ark_asset_namespace_tests {
    use super::{record_ark_asset, record_ark_asset_group};
    use crate::db::Database;
    use sqlx::postgres::PgPoolOptions;

    #[tokio::test]
    #[ignore = "requires TOKENBYTE_TEST_DATABASE_URL; creates and drops an isolated schema"]
    async fn asset_ids_are_unique_only_within_upstream_namespace() {
        let url = std::env::var("TOKENBYTE_TEST_DATABASE_URL")
            .expect("TOKENBYTE_TEST_DATABASE_URL must point to a test database");
        let schema = format!("tb_asset_test_{}", uuid::Uuid::new_v4().simple());
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .unwrap();
        sqlx::query(&format!("CREATE SCHEMA {schema}"))
            .execute(&admin)
            .await
            .unwrap();
        let pool = PgPoolOptions::new()
            .max_connections(8)
            .after_connect({
                let schema = schema.clone();
                move |conn, _| {
                    let sql = format!("SET search_path TO {schema}");
                    Box::pin(async move {
                        sqlx::query(&sql).execute(conn).await?;
                        Ok(())
                    })
                }
            })
            .connect(&url)
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE plugin_assets (
                user_id TEXT NOT NULL, asset_type TEXT NOT NULL, source TEXT NOT NULL,
                status TEXT NOT NULL, file_name TEXT NOT NULL, file_url TEXT NOT NULL,
                asset_id TEXT, category TEXT NOT NULL, plugin_ns TEXT NOT NULL,
                UNIQUE (plugin_ns, asset_id)
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE plugin_asset_groups (
                user_id TEXT NOT NULL, group_id TEXT NOT NULL, name TEXT NOT NULL,
                description TEXT, plugin_ns TEXT NOT NULL,
                UNIQUE (plugin_ns, group_id)
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        let db = Database { pool };

        record_ark_asset(
            &db,
            "user-a",
            "image",
            "https://example.test/a.png",
            "same-id",
            "uar:9",
        )
        .await
        .unwrap();
        record_ark_asset(
            &db,
            "user-b",
            "image",
            "https://example.test/b.png",
            "same-id",
            "uar:13",
        )
        .await
        .unwrap();
        record_ark_asset(&db, "user-a", "image", "", "same-id", "uar:9")
            .await
            .unwrap();
        assert!(matches!(
            record_ark_asset(&db, "user-b", "image", "", "same-id", "uar:9").await,
            Err(crate::error::AppError::Forbidden(_))
        ));
        assert!(record_ark_asset(&db, "user-a", "image", "", "", "uar:9")
            .await
            .is_err());

        record_ark_asset_group(&db, "user-a", "same-group", "A", None, "uar:9")
            .await
            .unwrap();
        record_ark_asset_group(&db, "user-b", "same-group", "B", None, "uar:13")
            .await
            .unwrap();
        assert!(matches!(
            record_ark_asset_group(&db, "user-b", "same-group", "B", None, "uar:9").await,
            Err(crate::error::AppError::Forbidden(_))
        ));

        let mut tasks = Vec::new();
        for n in 0..8 {
            let db = db.clone();
            tasks.push(tokio::spawn(async move {
                record_ark_asset_group(
                    &db,
                    &format!("user-{n}"),
                    "race-group",
                    "race",
                    None,
                    "uar:9",
                )
                .await
            }));
        }
        let mut successes = 0;
        for task in tasks {
            if task.await.unwrap().is_ok() {
                successes += 1;
            }
        }
        assert_eq!(successes, 1);
        let owners: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM plugin_asset_groups WHERE group_id = 'race-group' AND plugin_ns = 'uar:9'",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(owners, 1);

        let mut tasks = Vec::new();
        for n in 0..8 {
            let db = db.clone();
            tasks.push(tokio::spawn(async move {
                record_ark_asset(
                    &db,
                    &format!("user-{n}"),
                    "image",
                    "",
                    "race-asset",
                    "uar:9",
                )
                .await
            }));
        }
        let mut successes = 0;
        for task in tasks {
            if task.await.unwrap().is_ok() {
                successes += 1;
            }
        }
        assert_eq!(successes, 1);
        let owners: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM plugin_assets WHERE asset_id = 'race-asset' AND plugin_ns = 'uar:9'",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(owners, 1);

        sqlx::query("DROP TABLE plugin_assets")
            .execute(&db.pool)
            .await
            .unwrap();
        assert!(
            record_ark_asset(&db, "user-a", "image", "", "db-error", "uar:9")
                .await
                .is_err()
        );

        sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
            .execute(&admin)
            .await
            .unwrap();
    }
}

#[cfg(test)]
mod ark_asset_contract_tests {
    use super::{ark_upstream_error, filter_ark_list_result, validate_ark_list_filter};
    use crate::error::AppError;
    use serde_json::json;
    use std::collections::HashSet;

    #[test]
    fn list_filter_is_required_before_group_ids_are_injected() {
        for action in ["ListAssets", "ListAssetGroups"] {
            assert!(matches!(
                validate_ark_list_filter(action, &json!({"PageNumber": 1, "PageSize": 10})),
                Err(AppError::BadRequest(_))
            ));
            assert!(matches!(
                validate_ark_list_filter(action, &json!({"Filter": null})),
                Err(AppError::BadRequest(_))
            ));
            assert!(validate_ark_list_filter(action, &json!({"Filter": {}})).is_ok());
        }
        assert!(validate_ark_list_filter("GetAsset", &json!({})).is_ok());
    }

    #[test]
    fn list_total_count_excludes_other_users_resources() {
        let owned = HashSet::from(["asset-a".to_string(), "asset-b".to_string()]);
        let mut response = json!({
            "Result": {
                "Items": [{"Id": "asset-a"}, {"Id": "foreign"}],
                "TotalCount": 7
            }
        });
        filter_ark_list_result(&mut response, &owned);
        assert_eq!(response["Result"]["Items"], json!([{"Id": "asset-a"}]));
        assert_eq!(response["Result"]["TotalCount"], json!(6));
    }

    #[test]
    fn list_total_count_stays_zero_when_upstream_filter_matches_nothing() {
        let owned = HashSet::from(["asset-a".to_string()]);
        let mut response = json!({"Result": {"Items": [], "TotalCount": 0}});
        filter_ark_list_result(&mut response, &owned);
        assert_eq!(response["Result"]["Items"], json!([]));
        assert_eq!(response["Result"]["TotalCount"], json!(0));
    }

    #[test]
    fn list_cursor_response_without_total_count_is_not_augmented() {
        let owned = HashSet::from(["asset-a".to_string()]);
        let mut response = json!({
            "Result": {
                "Items": [{"Id": "asset-a"}, {"Id": "foreign"}],
                "NextCursor": "cursor-1"
            }
        });
        filter_ark_list_result(&mut response, &owned);
        assert_eq!(response["Result"]["Items"], json!([{"Id": "asset-a"}]));
        assert!(response["Result"].get("TotalCount").is_none());
        assert_eq!(response["Result"]["NextCursor"], json!("cursor-1"));
    }

    #[test]
    fn upstream_http_errors_keep_status_and_original_body() {
        let body = r#"{"ResponseMetadata":{"Error":{"Code":"NotFound.asset_id"}}}"#;
        let error = anyhow::Error::new(crate::services::volcengine::VolcHttpError {
            status: 404,
            body: body.to_string(),
        });
        match ark_upstream_error(error) {
            AppError::UpstreamHttpError(status, actual, None) => {
                assert_eq!(status, 404);
                assert_eq!(actual, body);
            }
            other => panic!("unexpected error: {other:?}"),
        }

        let error = anyhow::Error::new(
            crate::services::upstream_asset_client::UpstreamAssetHttpError {
                status: 429,
                body: body.to_string(),
            },
        );
        match ark_upstream_error(error) {
            AppError::UpstreamHttpError(status, actual, None) => {
                assert_eq!(status, 429);
                assert_eq!(actual, body);
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }
}

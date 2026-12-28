/*
 * tokensbyte opensource
 * (c) 2026 tokensbyte.ai
 * @copyright      Copyright netbcloud/wstianxia
 * @license        MIT (https://www.tokensbyte.ai/)
 */

//! Relay: POST /v1/audio/speech
//! 语音合成（TTS）端点，支持 OpenAI 兼容格式和火山 TTS V3 SSE 协议。
//! 遵循与 video.rs 一致的 7 步流水线模式。

use super::{forward, proxy, router, upstream_headers};
use crate::models::ApiToken;
use crate::{
    error::{AppError, AppResult},
    AppState,
};
use axum::{
    extract::{Extension, OriginalUri, State},
    response::Response,
    Json,
};
use std::sync::Arc;

// ── Content-Type 映射 ──────────────────────────────────────────

/// 根据音频格式返回对应的 MIME Content-Type
fn audio_content_type(format: &str) -> &'static str {
    match format {
        "mp3" => "audio/mpeg",
        "opus" | "ogg_opus" => "audio/ogg",
        "aac" => "audio/aac",
        "flac" => "audio/flac",
        "wav" => "audio/wav",
        "pcm" => "audio/pcm",
        _ => "audio/mpeg",
    }
}

// ── 火山 TTS V3 SSE 响应结构 ───────────────────────────────────

/// 火山 TTS V3 SSE 事件 JSON 结构
#[derive(serde::Deserialize)]
struct VolcTtsEvent {
    /// 状态码: 0 或 3000 表示成功，其他为错误
    code: i32,
    /// 状态消息
    #[serde(default)]
    message: String,
    /// Base64 编码的音频数据片段
    #[serde(default)]
    data: Option<String>,
    /// 用量信息（最后一个事件包含）
    #[serde(default)]
    usage: Option<VolcTtsUsage>,
}

/// 火山 TTS 用量
#[derive(serde::Deserialize)]
struct VolcTtsUsage {
    /// 文本字数
    #[serde(default)]
    text_words: Option<i32>,
}

// ── 主处理函数 ──────────────────────────────────────────────────

/// POST /v1/audio/speech — 语音合成
pub async fn audio_speech(
    State(state): State<Arc<AppState>>,
    Extension(token): Extension<ApiToken>,
    OriginalUri(uri): OriginalUri,
    headers: axum::http::HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> AppResult<Response> {
    let raw_path = uri.path();
    let entry_path = raw_path.to_string();
    // 判断是否为官方原生路由（/api/v3/tts/...），影响模型提取和响应格式
    let is_native_route = raw_path.starts_with("/api/");
    let request_content_str = serde_json::to_string(&body).unwrap_or_default();

    // 官方原生路由优先从 header 提取模型ID（X-Api-Resource-Id），兜底 body.model
    let model = if is_native_route {
        headers
            .get("x-api-resource-id")
            .and_then(|v| v.to_str().ok())
            .or_else(|| body["model"].as_str())
    } else {
        body["model"].as_str()
    }
    .ok_or_else(|| AppError::BadRequest("Missing required parameter: model".to_string()))?;

    // ── 1. Token 模型权限校验（渠道选择前快速拦截） ──
    proxy::check_model_permission(&state, &token, model, &entry_path, Some("音频")).await?;

    // ── 2. 用户上下文 ──
    let ctx = proxy::get_user_context(&state, &token.user_id).await?;

    // ── 3. 渠道选择 + HA failover ──
    let mut ha = crate::relay::ha::HaAttempt::begin(&state, token.high_availability).await;

    while ha.cont() {
        let start_time = std::time::Instant::now();
        let channel = match proxy::select_channel_for_model(
            &state,
            &token,
            model,
            &ctx.user_group,
            &ctx.level_id,
            &entry_path,
            &ha.exclude_aids,
            !ha.had_upstream,
            Some("音频"),
        )
        .await
        {
            Ok(c) => c,
            Err(e) => {
                ha.on_select_err(e);
                break;
            }
        };

        // ── 4. 预扣费检查（category = "音频"） ──
        let (pre_deduction, db_model, resolved_cat) =
            match proxy::check_access(&state, &token, model, &ctx, Some("音频"), Some(&channel))
                .await
            {
                Ok(v) => v,
                Err(e) => {
                    ha.on_access_err(e);
                    break;
                }
            };

        // ── 5. 转发规则解析（category = "音频"） ──
        let mut resolved = match forward::resolve_forward_rule(
            &state,
            model,
            &resolved_cat,
            &entry_path,
            Some(&channel),
            db_model.as_ref(),
            true,
        )
        .await
        {
            Err(e) => {
                ha.on_access_err(e);
                break;
            }
            Ok(Some(r)) => r,
            Ok(None) => {
                forward::infer_forward_from_base_url(
                    &channel.base_url,
                    &resolved_cat,
                    db_model.as_ref(),
                )
            }
        };
        // 根据渠道 base_url 修正 target_type
        forward::refine_target_type(&mut resolved, &channel.base_url);
        // 挂载渠道分组的自定义请求头（规则命中与透传兜底两条路都覆盖）
        forward::apply_channel_provider(&mut resolved, &channel);

        // Seed-TTS 3.0 把音色放在 URL 路径里：先定音色（body.voice → 规则 default_voice）、
        // 校验字符集（防路径注入），再替换 ${voice}。不含占位符的既有规则不受影响。
        if resolved.upstream_path.contains("${voice}") {
            let voice = body
                .get("voice")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(resolved.default_voice.trim())
                .to_string();
            if !is_safe_voice_id(&voice) {
                return Err(AppError::BadRequest(
                    "Invalid parameter: voice（需传入音色，或在转发规则中配置 default_voice；仅允许字母、数字、下划线与连字符）"
                        .to_string(),
                ));
            }
            resolved.upstream_path = resolved.upstream_path.replace("${voice}", &voice);
        } else if resolved.target_type == "volcengine_tts_v3" {
            tracing::warn!(
                "[Audio] volcengine_tts_v3 规则路径未配置 voice 占位符，音色无法上送: path={}",
                resolved.upstream_path
            );
        }

        // 模型映射：渠道内部映射 + 模型表别名映射
        let (final_resolved_model, mapping_source) =
            router::resolve_model(&channel, model, db_model.as_ref(), None);

        // 查询计费规则（供计费阶段使用）
        let mut db_rule =
            proxy::get_model_billing_rule(&state, model, Some(&channel), db_model.as_ref()).await;

        // ── 6. 请求体转换 ──
        let mut upstream_body: serde_json::Value = forward::transform_request_body(
            &resolved,
            &final_resolved_model,
            &body,
            &resolved_cat,
            db_rule.as_ref(),
            Some(&state.http_client),
        )
        .await;

        let url = forward::build_upstream_url(
            &channel.base_url,
            &resolved,
            &final_resolved_model,
            &channel.api_key,
        );

        // 提取请求文本字符数（OpenAI input / 火山 req_params.text / 旧版 request.text）
        let request_text_chars: i32 = body
            .get("input")
            .and_then(|v| v.as_str())
            .or_else(|| {
                body.get("req_params")
                    .and_then(|r| r.get("text"))
                    .and_then(|v| v.as_str())
            })
            .or_else(|| {
                body.get("request")
                    .and_then(|r| r.get("text"))
                    .and_then(|v| v.as_str())
            })
            .map(billing_chars)
            .unwrap_or(0);

        // 提取音频格式（OpenAI response_format / 火山 req_params.audio_params.format）
        let response_format = body
            .get("response_format")
            .and_then(|v| v.as_str())
            .or_else(|| {
                body.get("req_params")
                    .and_then(|r| r.get("audio_params"))
                    .and_then(|a| a.get("format"))
                    .and_then(|v| v.as_str())
            })
            .unwrap_or("mp3")
            .to_string();

        // 【一条日志原则】请求前预记录日志
        let ep = format!(
            "{}|{}",
            raw_path,
            resolved
                .upstream_path
                .replace("${model}", &final_resolved_model)
        );

        tracing::info!(
            "[Audio] 模型={} 目标类型={} URL={} 文本字符数={}",
            model,
            resolved.target_type,
            url,
            request_text_chars
        );

        if ha.pending_log_id.is_none() {
            ha.set_pending(
                proxy::record_pending_log(proxy::PendingLog {
                    state: &state,
                    user_id: &token.user_id,
                    token_id: token.id,
                    model: model,
                    endpoint: &ep,
                    is_stream: 0,
                    request_content: Some(&request_content_str),
                    upstream_url: Some(&url),
                    channel: &channel,
                    billing_model_hint: None,
                    plugin_tag: None,
                    category: Some(resolved_cat.as_str()),
                    db_model: db_model.as_ref(),
                    forward_eid: Some(&resolved.eid),
                    requested_log_id: None,
                })
                .await,
            );
        }

        // 【连接保护】上游请求+预扣+落库放独立 task，客户端断开后仍能完成
        let is_sse = raw_path.ends_with("/sse");
        let pending_log_id = ha.pending_log_id;
        let timeout_ctx = ha.timeout_ctx();
        let fail_buf = ha.buf();

        let result_rx = super::spawn_protected({
            let state = state.clone();
            let token = token.clone();
            let channel = channel.clone();
            let model = model.to_string();
            let request_content_str = request_content_str.clone();
            let response_format = response_format.clone();
            let ctx = ctx.clone();
            let url = url.clone();
            let ep = ep.clone();
            let db_model = db_model.clone();
            let resolved_cat = resolved_cat.clone();
            async move {
                // 先打上游；业务成功后再预扣（对齐 chat，缩短失败路径冻账窗口）
                let builder = state
                    .http_client
                    .post(&url)
                    .header("Content-Type", "application/json");
                let mut builder = forward::apply_request_auth(
                    builder,
                    &resolved,
                    &channel.api_key,
                    &mut upstream_body,
                    &channel.base_url,
                );
                // volcengine_tts 额外注入：模型版本标识、请求ID（文档必填）、用量返回 header
                if resolved.target_type == "volcengine_tts" {
                    builder = builder
                        .header("X-Api-Resource-Id", &final_resolved_model)
                        .header("X-Api-Request-Id", ulid::Ulid::new().to_string())
                        .header("X-Control-Require-Usage-Tokens-Return", "*");
                }
                let builder =
                    crate::services::http_client::with_timeout(builder, timeout_ctx.resolve());
                let resp = match builder.send().await {
                    Ok(resp) => resp,
                    Err(e) => {
                        let err_msg = e.to_string();
                        let latency_ms = start_time.elapsed().as_millis() as u32;
                        let bill = crate::relay::ha::FailBill::transport(
                            latency_ms,
                            err_msg,
                            &request_content_str,
                            upstream_body.to_string(),
                        );
                        return Err(crate::relay::ha::HaAttempt::park(&fail_buf, bill, None));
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
                        upstream_body.to_string(),
                    );
                    return Err(crate::relay::ha::HaAttempt::park(
                        &fail_buf,
                        bill,
                        Some(upstream_hdrs),
                    ));
                }

                // 根据 target_type 和路由类型分发响应处理
                let (resp_body, text_characters, resp_summary) = if resolved.target_type
                    == "volcengine_tts"
                {
                    // 在所有权被 raw_response 消耗前提取响应头
                    let upstream_hdrs = resp.headers().clone();
                    let default_ct = if is_sse {
                        "text/event-stream"
                    } else {
                        audio_content_type(&response_format)
                    };
                    let upstream_ct = upstream_headers::header_str(&upstream_hdrs, "content-type")
                        .unwrap_or(default_ct)
                        .to_string();

                    let raw_response = resp.text().await.unwrap_or_default();

                    // 检查并记录火山 TTS 的业务错误（原生路由退费并透传 200，兼容路由退费并返回推断状态码）
                    if let Some(err_json) = detect_volcengine_tts_error(&raw_response) {
                        let latency_ms = start_time.elapsed().as_millis() as u32;
                        if is_native_route {
                            let _ = record_volcengine_tts_error(
                                &state,
                                &token,
                                &channel,
                                &model,
                                0.0,
                                0.0,
                                &ep,
                                &err_json,
                                latency_ms,
                                &request_content_str,
                                &raw_response,
                                &upstream_body.to_string(),
                                pending_log_id,
                                db_model.as_ref(),
                            )
                            .await;

                            let body = upstream_headers::with_content_type(
                                &upstream_hdrs,
                                &upstream_ct,
                                raw_response,
                            );
                            return Ok(body);
                        } else {
                            let display_err = if let Ok(event) =
                                serde_json::from_str::<VolcTtsEvent>(&err_json)
                            {
                                format!(
                                    "火山 TTS 错误: code={}, message={}",
                                    event.code, event.message
                                )
                            } else {
                                err_json.clone()
                            };
                            let status_code = proxy::infer_error_status_code_from_str(&display_err);
                            let bill = crate::relay::ha::FailBill::http(
                                latency_ms,
                                status_code,
                                display_err.clone(),
                                &request_content_str,
                                upstream_body.to_string(),
                            )
                            .content(Some(raw_response))
                            .client(display_err);
                            return Err(crate::relay::ha::HaAttempt::park(
                                &fail_buf,
                                bill,
                                Some(upstream_hdrs),
                            ));
                        }
                    }

                    if is_native_route {
                        // 官方原生路由：透传上游 SSE/Chunked 响应原文，同时提取 usage.text_words 用于计费
                        let chars = extract_volcengine_tts_usage(&raw_response)
                            .unwrap_or(request_text_chars);
                        let mode_str = if is_sse { "SSE" } else { "Chunked" };
                        let summary = format!(
                            "{} 透传 {} bytes, {}字符",
                            mode_str,
                            raw_response.len(),
                            chars
                        );
                        let body = upstream_headers::with_content_type(
                            &upstream_hdrs,
                            &upstream_ct,
                            raw_response.clone(),
                        );
                        (body, chars, summary)
                    } else {
                        // OpenAI 兼容路由：解析 SSE 事件流 → Base64 解码 → 返回二进制音频流
                        match consume_volcengine_tts_sse(&raw_response, request_text_chars) {
                            Ok((bytes, chars)) => {
                                let summary =
                                    format!("音频数据 {} bytes, {}字符", bytes.len(), chars);
                                let content_type = audio_content_type(&response_format);
                                let body = upstream_headers::with_content_type(
                                    &upstream_hdrs,
                                    content_type,
                                    bytes,
                                );
                                (body, chars, summary)
                            }
                            Err(err_msg) => {
                                // SSE 事件级错误（HTTP 200 但业务失败，如 Invalid X-Api-Key）
                                let latency_ms = start_time.elapsed().as_millis() as u32;
                                let status_code = proxy::infer_error_status_code_from_str(&err_msg);
                                let bill = crate::relay::ha::FailBill::http(
                                    latency_ms,
                                    status_code,
                                    err_msg.clone(),
                                    &request_content_str,
                                    upstream_body.to_string(),
                                )
                                .content(Some(raw_response))
                                .client(err_msg);
                                return Err(crate::relay::ha::HaAttempt::park(
                                    &fail_buf,
                                    bill,
                                    Some(upstream_hdrs),
                                ));
                            }
                        }
                    }
                } else if resolved.target_type == "volcengine_tts_v3" {
                    // Seed-TTS 3.0：NDJSON 整段读取后原样透传（不拼音频），按 final.usage.characters 计费
                    let upstream_hdrs = resp.headers().clone();
                    let upstream_ct = upstream_headers::header_str(&upstream_hdrs, "content-type")
                        .unwrap_or("application/x-ndjson")
                        .to_string();
                    let raw_response = resp.text().await.unwrap_or_default();

                    // HTTP 200 但业务失败：出现错误帧，或一帧音频都没有
                    let err_msg = match detect_tts_v3_error(&raw_response) {
                        Some(frame) => Some(match serde_json::from_str::<VolcTtsV3Frame>(&frame) {
                            Ok(event) => format!(
                                "火山 TTS 3.0 错误: code={}, message={}",
                                event.code, event.message
                            ),
                            Err(_) => frame,
                        }),
                        None if !tts_v3_has_audio(&raw_response) => {
                            Some("火山 TTS 3.0 未返回音频数据".to_string())
                        }
                        None => None,
                    };
                    if let Some(display_err) = err_msg {
                        let latency_ms = start_time.elapsed().as_millis() as u32;
                        let status_code = proxy::infer_error_status_code_from_str(&display_err);
                        let bill = crate::relay::ha::FailBill::http(
                            latency_ms,
                            status_code,
                            display_err.clone(),
                            &request_content_str,
                            upstream_body.to_string(),
                        )
                        .content(Some(raw_response))
                        .client(display_err);
                        return Err(crate::relay::ha::HaAttempt::park(
                            &fail_buf,
                            bill,
                            Some(upstream_hdrs),
                        ));
                    }

                    let chars = extract_tts_v3_usage(&raw_response).unwrap_or(request_text_chars);
                    let summary = format!(
                        "NDJSON 透传 {} bytes, {}字符",
                        raw_response.len(),
                        chars
                    );
                    let body = upstream_headers::with_content_type(
                        &upstream_hdrs,
                        &upstream_ct,
                        raw_response,
                    );
                    (body, chars, summary)
                } else {
                    let upstream_hdrs = resp.headers().clone();
                    let upstream_ct = upstream_headers::header_str(&upstream_hdrs, "content-type")
                        .unwrap_or(audio_content_type(&response_format))
                        .to_string();
                    let bytes = resp.bytes().await.unwrap_or_default();
                    let summary = format!("音频数据 {} bytes", bytes.len());
                    let body =
                        upstream_headers::with_content_type(&upstream_hdrs, upstream_ct, bytes);
                    (body, request_text_chars, summary)
                };

                let pre_deduct_gift = proxy::pre_deduct_or_intercept(
                    &state,
                    &token,
                    &channel,
                    &model,
                    pre_deduction,
                    &ep,
                    start_time,
                    0,
                    &request_content_str,
                    &upstream_body.to_string(),
                    None,
                    pending_log_id,
                    db_model.as_ref(),
                    Some(resolved_cat.as_str()),
                )
                .await?;

                // ── 计费结算 ──
                let latency_ms = start_time.elapsed().as_millis() as u32;

                // 构建 features，将文本字符数填入 text_characters
                let mut features = crate::relay::usage_extractor::ExtractedFeatures::default();
                features.text_characters = Some(text_characters);

                // 将 text_characters 记入 completion_tokens 字段（复用现有的 token 计量字段）
                let usage_tokens = crate::relay::usage_extractor::UsageTokens {
                    completion: text_characters,
                    total: text_characters,
                    ..Default::default()
                };

                let (cost, mut billing_detail) = crate::relay::calculate_relay_cost(
                    &state,
                    db_model.as_ref(),
                    db_rule.as_mut(),
                    &channel,
                    &ctx,
                    &usage_tokens,
                    &features,
                    mapping_source.as_deref(),
                    &model,
                    &final_resolved_model,
                )
                .await;
                // 补充语音合成描述
                billing_detail = format!("语音合成 {}字符 | {}", text_characters, billing_detail);

                proxy::record_and_bill_inner(proxy::BillRecord {
                    state: &state,
                    token: &token,
                    channel: &channel,
                    model: &model,
                    prompt_tokens: 0,
                    completion_tokens: text_characters,
                    cached_tokens: 0,
                    cost: cost,
                    pre_deducted: pre_deduction,
                    pre_deduct_gift: pre_deduct_gift,
                    status_code: 200,
                    endpoint: &ep,
                    error_msg: None,
                    latency_ms: latency_ms,
                    is_stream: 0,
                    request_content: Some(request_content_str),
                    response_content: Some(resp_summary),
                    upstream_req_content: Some(upstream_body.to_string()),
                    billing_detail: Some(billing_detail),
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

                Ok(resp_body)
            }
        });

        match result_rx.await {
            Ok(result) => match result {
                Ok(resp) => {
                    let ms = start_time.elapsed().as_millis() as u32;
                    ha.ok(&state, &channel, &url, ms).await;
                    return Ok(resp);
                }
                Err(e) => {
                    if ha
                        .fail(
                            &crate::relay::ha::HaBillCtx::new(&state, &token, model, &ep)
                                .category(resolved_cat.as_str())
                                .db(db_model.as_ref()),
                            &channel,
                            e,
                            Some(&url),
                        )
                        .await
                    {
                        ha.bump();
                        continue;
                    }
                    break;
                }
            },
            Err(_) => {
                ha.last_err = AppError::Internal("请求处理任务异常终止".into());
                break;
            }
        }
    } // end while

    Err(ha
        .finish(
            &crate::relay::ha::HaBillCtx::new(&state, &token, model, &entry_path).category("音频"),
        )
        .await)
}

// ── 火山 TTS V3 响应解析 ───────────────────────────────────

/// 从火山 TTS V3 SSE 响应文本中提取 usage.text_words（最后一个事件包含）。
/// 轻量级函数：仅解析 JSON 事件提取用量，不解码音频数据。
/// 返回 None 表示上游未返回用量。
fn extract_volcengine_tts_usage(body_text: &str) -> Option<i32> {
    let mut text_words: Option<i32> = None;
    for line in body_text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let json_str = if line.starts_with("data: ") {
            &line[6..]
        } else if line.starts_with("data:") {
            &line[5..]
        } else {
            line
        };
        if let Ok(event) = serde_json::from_str::<VolcTtsEvent>(json_str) {
            if let Some(ref usage) = event.usage {
                if let Some(tw) = usage.text_words {
                    text_words = Some(tw);
                }
            }
        }
    }
    text_words
}

/// 解析火山 TTS V3 SSE 响应文本，解码 Base64 音频片段并拼接。
/// 返回 Ok((完整音频字节, 文本字符数)) 或 Err(错误描述)。
/// 调用方负责读取原始响应文本，以便在错误时用于日志记录。
fn consume_volcengine_tts_sse(
    body_text: &str,
    fallback_chars: i32,
) -> Result<(Vec<u8>, i32), String> {
    use base64::Engine;

    let mut audio_buf: Vec<u8> = Vec::new();
    let mut text_words: Option<i32> = None;

    for line in body_text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        // 兼容 "data: {...}" 前缀和纯 JSON 行
        let json_str = if line.starts_with("data: ") {
            &line[6..]
        } else if line.starts_with("data:") {
            &line[5..]
        } else {
            line
        };

        let event: VolcTtsEvent = match serde_json::from_str(json_str) {
            Ok(e) => e,
            Err(_) => continue,
        };

        // 兼容多种成功/完成码：0=数据块成功, 3000=文档标注成功, 20000000=流结束确认
        if event.code != 0 && event.code != 3000 && event.code != 20000000 {
            return Err(format!(
                "火山 TTS 错误: code={}, message={}",
                event.code, event.message
            ));
        }

        // 解码 Base64 音频数据片段并拼接
        if let Some(ref b64_data) = event.data {
            if !b64_data.is_empty() {
                if let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(b64_data) {
                    audio_buf.extend_from_slice(&decoded);
                }
            }
        }

        // 提取用量（最后一个事件包含 usage.text_words）
        if let Some(ref usage) = event.usage {
            if let Some(tw) = usage.text_words {
                text_words = Some(tw);
            }
        }
    }

    if audio_buf.is_empty() {
        return Err("火山 TTS 未返回音频数据".to_string());
    }

    // 优先使用上游返回的 text_words，否则回落到请求文本字符数
    let final_chars = text_words.unwrap_or(fallback_chars);
    Ok((audio_buf, final_chars))
}

/// 检查火山 TTS V3 SSE 或 Chunked 响应体文本中是否包含错误事件。
/// 如果包含，返回代表错误的原始 JSON 字符串（原生响应结构）。
fn detect_volcengine_tts_error(body_text: &str) -> Option<String> {
    for line in body_text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        let json_str = if line.starts_with("data: ") {
            &line[6..]
        } else if line.starts_with("data:") {
            &line[5..]
        } else {
            line
        };

        if let Ok(event) = serde_json::from_str::<VolcTtsEvent>(json_str) {
            // 兼容多种成功/完成码：0=数据块成功, 3000=文档标注成功, 20000000=流结束确认
            if event.code != 0 && event.code != 3000 && event.code != 20000000 {
                return Some(json_str.to_string());
            }
        }
    }
    None
}

/// 记录火山 TTS 错误日志并执行退费结算（不包装错误类型：原生路径可仍返回 200 透传）。
/// 返回已规范化的状态码，兼容路由须用同一码构造 `upstream_fail`，避免日志与 HA/客户端不一致。
async fn record_volcengine_tts_error(
    state: &Arc<AppState>,
    token: &ApiToken,
    channel: &crate::models::Channel,
    model: &str,
    pre_deduction: f64,
    pre_deduct_gift: f64,
    ep: &str,
    err_msg: &str,
    latency_ms: u32,
    request_content_str: &str,
    raw_response: &str,
    upstream_body_str: &str,
    pending_log_id: Option<i64>,
    db_model: Option<&crate::models::Model>,
) -> u16 {
    let status_code = proxy::infer_error_status_code_from_str(err_msg);
    let (status_code, _) = proxy::record_zero_cost_fail(proxy::ZeroCostUpstreamFail {
        state,
        token,
        channel,
        model,
        prefer_http_status: Some(status_code),
        endpoint: ep,
        latency_ms,
        is_stream: 0,
        request_content: request_content_str.to_string(),
        response_body: err_msg.to_string(),
        response_content: Some(raw_response.to_string()),
        upstream_req_content: Some(upstream_body_str.to_string()),
        billing_detail: None,
        hint_category: Some(
            db_model
                .and_then(|m| m.type_name.as_deref())
                .unwrap_or("音频"),
        ),
        pending_log_id,
        billing_model_hint: None,
        db_model,
        client_msg: Some(err_msg),
        pre_deducted: pre_deduction,
        pre_deduct_gift,
    })
    .await;
    status_code
}

// ── Seed-TTS 3.0 新接口（NDJSON）响应解析 ──────────────────────

/// 新接口 NDJSON 帧：
/// `{"event":"ready","session_id":…}` → `{"event":"audio","audio":"<base64>"}` ×N
/// → `{"event":"final","usage":{"characters":N}}`；失败为 `{"event":"error","code":…,"message":…}`
#[derive(serde::Deserialize)]
struct VolcTtsV3Frame {
    #[serde(default)]
    event: String,
    #[serde(default)]
    code: i64,
    #[serde(default)]
    message: String,
    #[serde(default)]
    audio: Option<String>,
    #[serde(default)]
    usage: Option<VolcTtsV3Usage>,
}

/// 新接口用量（官方按「汉字计 2、其余计 1」统计）
#[derive(serde::Deserialize)]
struct VolcTtsV3Usage {
    #[serde(default)]
    characters: Option<i32>,
}

/// 逐行解析 NDJSON（兼容 `data:` 前缀），返回解析成功的帧及其原始 JSON 串。
fn iter_tts_v3_frames(body_text: &str) -> Vec<(VolcTtsV3Frame, String)> {
    let mut frames = Vec::new();
    for line in body_text.lines() {
        let json_str = tts_event_json_line(line);
        if json_str.is_empty() {
            continue;
        }
        if let Ok(frame) = serde_json::from_str::<VolcTtsV3Frame>(json_str) {
            frames.push((frame, json_str.to_string()));
        }
    }
    frames
}

/// 取一帧里的 `usage.characters`（后出现的覆盖先出现的，即取 final 帧的值）
fn extract_tts_v3_usage(body_text: &str) -> Option<i32> {
    let mut characters: Option<i32> = None;
    for (frame, _) in iter_tts_v3_frames(body_text) {
        if let Some(c) = frame.usage.and_then(|u| u.characters) {
            characters = Some(c);
        }
    }
    characters
}

/// 是否含非空音频帧。200 但一帧音频都没有 ⇒ 合成失败，不计费。
fn tts_v3_has_audio(body_text: &str) -> bool {
    iter_tts_v3_frames(body_text).into_iter().any(|(frame, _)| {
        frame
            .audio
            .as_deref()
            .map(|a| !a.trim().is_empty())
            .unwrap_or(false)
    })
}

/// 首个错误帧（`event == "error"` 或 `code != 0`）的原始 JSON；无错误返回 None
fn detect_tts_v3_error(body_text: &str) -> Option<String> {
    iter_tts_v3_frames(body_text)
        .into_iter()
        .find(|(frame, _)| frame.event == "error" || frame.code != 0)
        .map(|(_, raw)| raw)
}

/// 从 SSE / NDJSON 的一行里取出 JSON 主体；非数据行返回空串
fn tts_event_json_line(line: &str) -> &str {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return "";
    }
    if let Some(rest) = trimmed.strip_prefix("data: ") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("data:") {
        rest
    } else {
        trimmed
    }
}

/// 音色 ID 白名单字符集：音色要拼进上游 URL 路径，须挡住 `/`、空格、`..` 等注入
fn is_safe_voice_id(voice: &str) -> bool {
    !voice.is_empty()
        && voice
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// 上游语音合成的官方计数字径：汉字计 2、其余字符计 1，SSML 标签本身不计。
/// 用于无 `usage` 时的兜底，也用于 OpenAI 透传语音规则（如 Qwen）的请求字符数。
pub fn billing_chars(text: &str) -> i32 {
    strip_ssml_tags(text)
        .chars()
        .map(|c| if is_han(c) { 2 } else { 1 })
        .sum()
}

/// 剥离 `<…>` 形式的 SSML 标签（标签外的 `<` 视为正文）
fn strip_ssml_tags(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '<' && chars.peek().is_some_and(|n| !n.is_whitespace()) {
            for skipped in chars.by_ref() {
                if skipped == '>' {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// CJK 表意文字（含简繁、日文汉字、韩文汉字与扩展区）；假名/谚文按 1 计
fn is_han(c: char) -> bool {
    matches!(
        c as u32,
        0x3400..=0x4DBF      // CJK 扩展 A
            | 0x4E00..=0x9FFF // CJK 统一表意文字
            | 0xF900..=0xFAFF // CJK 兼容表意文字
            | 0x20000..=0x2FA1F // CJK 扩展 B–F、兼容表意文字补充
    )
}

#[cfg(test)]
mod tts_v3_transform_tests {
    use super::*;

    fn fwd_v3() -> forward::ResolvedForward {
        forward::ResolvedForward {
            target_type: "volcengine_tts_v3".to_string(),
            upstream_path: "/api/v3/text-to-speech/${voice}/streaming".to_string(),
            auth_type: "volcengine_tts".to_string(),
            default_voice: "multi_female_tuanzi_v3_uranus_bigtts".to_string(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn v3_builds_official_body_from_openai_fields() {
        let resolved = fwd_v3();
        let body = serde_json::json!({
            "model": "doubao-seed-tts-3.0",
            "input": "你好，欢迎使用语音合成。",
            "voice": "zh_female_vv_uranus_bigtts",
            "response_format": "mp3",
            "speed": 1.2,
            "enable_subtitle": false
        });
        let out =
            forward::transform_request_body(&resolved, "seed-tts-3.0", &body, "音频", None, None)
                .await;
        assert_eq!(out["text"], "你好，欢迎使用语音合成。");
        assert_eq!(out["model_id"], "seed-tts-3.0");
        assert_eq!(out["output_format"]["format"], "mp3");
        assert_eq!(out["output_format"]["sample_rate"], 24000);
        assert_eq!(out["output_format"]["bit_rate"], 64000);
        assert_eq!(out["enable_subtitle"], false);
        // OpenAI 专有字段不得残留
        for key in [
            "input",
            "voice",
            "model",
            "speed",
            "response_format",
            "sample_rate",
            "bit_rate",
        ] {
            assert!(out.get(key).is_none(), "字段 {} 未被剔除: {}", key, out);
        }
    }

    #[tokio::test]
    async fn v3_keeps_explicit_output_format() {
        let resolved = fwd_v3();
        let body = serde_json::json!({
            "model": "doubao-seed-tts-3.0",
            "input": "hi",
            "output_format": {"format": "pcm", "sample_rate": 16000, "bit_rate": 256000}
        });
        let out =
            forward::transform_request_body(&resolved, "seed-tts-3.0", &body, "音频", None, None)
                .await;
        assert_eq!(out["output_format"]["format"], "pcm");
        assert_eq!(out["output_format"]["sample_rate"], 16000);
        assert_eq!(out["output_format"]["bit_rate"], 256000);
    }

    #[test]
    fn v3_auth_headers_only_api_key() {
        let resolved = fwd_v3();
        let headers = forward::build_auth_headers(&resolved, "KEY123", true);
        assert_eq!(
            headers,
            vec![("X-Api-Key".to_string(), "KEY123".to_string())]
        );
    }

    #[test]
    fn parses_default_voice_from_rule_config() {
        let cfg = serde_json::json!({
            "target_type": "volcengine_tts_v3",
            "auth_type": "volcengine_tts",
            "default_voice": "multi_female_tuanzi_v3_uranus_bigtts",
            "path_rewrite": {"old": "/v1/audio/speech", "new": "/api/v3/text-to-speech/${voice}/streaming"}
        });
        let r = forward::parse_forward_config(&cfg, "/v1/audio/speech", "eid-1", None);
        assert_eq!(r.target_type, "volcengine_tts_v3");
        assert_eq!(r.default_voice, "multi_female_tuanzi_v3_uranus_bigtts");
        assert_eq!(
            r.upstream_path,
            "/api/v3/text-to-speech/${voice}/streaming".to_string()
        );
        // 未配置该键的规则保持空串，不影响既有 target_type
        let plain = forward::parse_forward_config(&serde_json::json!({}), "/v1/audio/speech", "", None);
        assert_eq!(plain.default_voice, "");
    }
}

#[cfg(test)]
mod tts_v3_response_tests {
    use super::*;

    const SAMPLE: &str = r#"{"event":"ready","session_id":"sess-1"}
{"audio":"//OExHsjg669lsGFUWVbXUh8yuT=","event":"audio"}
{"audio":"//OExJAlW6atTsjLbTzD5PTgFaMKCRaZ=","event":"audio"}
{"reason":"TTS_STREAM_FINAL_REASON_CLOSED","is_final":true,"event":"final","usage":{"characters":22}}"#;

    #[test]
    fn reads_usage_from_final_frame() {
        assert_eq!(extract_tts_v3_usage(SAMPLE), Some(22));
        assert!(tts_v3_has_audio(SAMPLE));
        assert_eq!(detect_tts_v3_error(SAMPLE), None);
    }

    #[test]
    fn missing_usage_falls_back_to_caller() {
        let no_usage = "{\"event\":\"ready\"}\n{\"audio\":\"AAA=\",\"event\":\"audio\"}";
        assert_eq!(extract_tts_v3_usage(no_usage), None);
        assert!(tts_v3_has_audio(no_usage));
    }

    #[test]
    fn detects_error_frame_and_empty_audio() {
        let err = "{\"event\":\"error\",\"code\":45000001,\"message\":\"Invalid X-Api-Key\"}";
        let raw = detect_tts_v3_error(err).expect("应识别为错误帧");
        assert!(raw.contains("45000001"));
        assert!(!tts_v3_has_audio(err));
        // 200 + 只有 ready，没有音频帧：按失败处理
        assert!(!tts_v3_has_audio("{\"event\":\"ready\"}"));
    }

    #[test]
    fn ignores_non_json_lines() {
        assert_eq!(extract_tts_v3_usage("event: message\ndata: not-json"), None);
        assert_eq!(extract_tts_v3_usage("data: {\"usage\":{\"characters\":9}}"), Some(9));
    }

    #[test]
    fn voice_id_charset_blocks_path_injection() {
        assert!(is_safe_voice_id("multi_female_tuanzi_v3_uranus_bigtts"));
        assert!(is_safe_voice_id("zh_female_vv_uranus_bigtts"));
        // 音色 ID 不含点号；放行的话 `..` 就能改路径，故一并拒绝
        for bad in [
            "",
            "seed-tts-3.0",
            "../etc",
            "a b",
            "a/b",
            "a?b=c",
            "中文音色",
            "a\nb",
        ] {
            assert!(!is_safe_voice_id(bad), "应拒绝: {:?}", bad);
        }
    }

    #[test]
    fn billing_chars_counts_han_double() {
        // 「你好，欢迎使用语音合成。」= 10 汉字×2 + 2 中文标点×1 = 22，
        // 与新接口 final.usage.characters 的实测值一致
        assert_eq!(billing_chars("你好，欢迎使用语音合成。"), 22);
        assert_eq!(billing_chars("hello"), 5);
        assert_eq!(billing_chars(""), 0);
        // 日文假名、韩文谚文按 1；汉字（含日文汉字）按 2
        assert_eq!(billing_chars("あアア"), 3);
        assert_eq!(billing_chars("한글"), 2);
        assert_eq!(billing_chars("漢"), 2);
        // CJK 扩展 B 区（非 BMP）同样按 2
        assert_eq!(billing_chars("\u{20000}"), 2);
        // SSML 标签不计入
        assert_eq!(billing_chars("<speak>你好</speak>"), 4);
        assert_eq!(billing_chars("<break time=\"500ms\"/>你好"), 4);
        // 未转义的裸尖括号按标签剥掉（SSML 规范要求正文里的 < 写作 &lt;）
        assert_eq!(billing_chars("a<b>c"), 2);
        assert_eq!(billing_chars("1 &lt; 2 <speak>x</speak>"), 10);
    }
}

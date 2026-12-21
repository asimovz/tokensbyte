/*
 * tokensbyte opensource
 * (c) 2026 tokensbyte.ai
 * @copyright      Copyright netbcloud/wstianxia
 * @license        MIT (https://www.tokensbyte.ai/)
 */

use axum::{
    extract::{Path, State},
    http::HeaderMap,
    Json,
};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::Row;
use std::sync::Arc;

use crate::error::{AppError, AppResult};
use crate::models::model::validate_v2_time_multiplier_config;
use crate::models::{BillingRule, CreateBillingRuleRequest, UpdateBillingRuleRequest};
use crate::AppState;

const EDITOR_PROTOCOL: &str = "x-billing-editor-protocol";
const RULE_REVISION: &str = "x-billing-rule-revision";
const SCHEMA_MARKER: &str = "time_multiplier_schema_version";
const V2_ADMISSION_FILE: &str = "/run/tokensbyte-release/weekly-billing-enabled";

#[derive(sqlx::FromRow)]
struct RuleSnapshot {
    #[sqlx(flatten)]
    rule: BillingRule,
    // Use the whole persisted row, including full DB timestamp precision (DbTs at the API
    // boundary truncates to milliseconds). Never expose the internal digest source itself.
    revision_source: sqlx::types::Json<Value>,
}

#[derive(Serialize)]
pub struct VersionedBillingRule {
    #[serde(flatten)]
    rule: BillingRule,
    revision: String,
}

impl RuleSnapshot {
    fn revision(&self) -> AppResult<String> {
        revision_of(&self.revision_source.0)
    }

    fn into_api(self) -> AppResult<VersionedBillingRule> {
        let revision = self.revision()?;
        Ok(VersionedBillingRule {
            rule: self.rule,
            revision,
        })
    }
}

fn revision_of(row: &Value) -> AppResult<String> {
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(row)?)))
}

fn editor_conflict() -> AppError {
    AppError::Conflict("计费规则版本已变更或编辑器已过期，请刷新后重试".to_string())
}

struct MutationHeaders<'a> {
    v2: bool,
    revision: Option<&'a str>,
}

fn read_header<'a>(headers: &'a HeaderMap, name: &'static str) -> AppResult<Option<&'a str>> {
    if headers.get_all(name).iter().nth(1).is_some() {
        return Err(editor_conflict());
    }
    headers
        .get(name)
        .map(|v| v.to_str().map_err(|_| editor_conflict()))
        .transpose()
}

impl<'a> MutationHeaders<'a> {
    fn read(headers: &'a HeaderMap) -> AppResult<Self> {
        let v2 = match read_header(headers, EDITOR_PROTOCOL)? {
            None => false,
            Some("2") => true,
            Some(_) => return Err(editor_conflict()),
        };
        let revision = read_header(headers, RULE_REVISION)?;
        if !v2 && revision.is_some() {
            return Err(editor_conflict());
        }
        Ok(Self { v2, revision })
    }

    fn check_revision(&self, current: &str) -> AppResult<()> {
        if self.v2 && self.revision != Some(current) {
            return Err(editor_conflict());
        }
        Ok(())
    }
}

fn payload_is_v2(config: Option<&Value>) -> AppResult<bool> {
    match config.and_then(|config| config.get(SCHEMA_MARKER)) {
        None => Ok(false),
        Some(marker) if marker.as_u64() == Some(2) => Ok(true),
        Some(_) => Err(AppError::BadRequest("不支持此计费规则格式版本".to_string())),
    }
}

// Unmarked history can still contain preview-only keys. Permit those to be carried
// forward unchanged or removed as before, but only schema v2 may author them.
fn check_unversioned_schedule_fields(current: Option<&Value>, replacement: &Value) -> AppResult<()> {
    fn unchanged_or_absent(incoming: &Value, previous: Option<&Value>, key: &str) -> bool {
        incoming.get(key).is_none_or(|value| Some(value) == previous.and_then(|p| p.get(key)))
    }

    let top_keys_ok = ["invert_time_multipliers", "invert_remainder_multiplier"]
        .iter()
        .all(|key| unchanged_or_absent(replacement, current, key));
    let previous_items = current
        .and_then(|value| value.get("time_multipliers"))
        .and_then(Value::as_array);
    let items_ok = replacement
        .get("time_multipliers")
        .and_then(Value::as_array)
        .is_none_or(|items| {
            items.iter().enumerate().all(|(index, item)| {
                let previous_item = previous_items.and_then(|items| items.get(index));
                ["days", "all_day"].iter().all(|key| unchanged_or_absent(item, previous_item, key))
            })
        });
    if !top_keys_ok || !items_ok {
        return Err(AppError::BadRequest(
            "新增或修改星期、全天和未规划倍率须使用新版计费规则格式".to_string(),
        ));
    }
    Ok(())
}

fn v2_writes_enabled() -> bool {
    // Fail closed on a missing/unreadable flag, unexpected file type, or symlink. The
    // containing directory must be managed by the release operator, never by the app user.
    std::fs::symlink_metadata(V2_ADMISSION_FILE).is_ok_and(|m| m.file_type().is_file())
}

fn check_schema_protocol(
    editor_v2: bool,
    current_v2: bool,
    config_present: bool,
    incoming_v2: bool,
    writes_enabled: bool,
) -> AppResult<()> {
    if (current_v2 || incoming_v2) && !editor_v2 {
        return Err(editor_conflict());
    }
    if (current_v2 || incoming_v2) && !writes_enabled {
        return Err(AppError::Conflict("按星期计费规则的写入暂未开放".to_string()));
    }
    if current_v2 && config_present && !incoming_v2 {
        return Err(AppError::Conflict("不可移除计费规则的格式版本".to_string()));
    }
    Ok(())
}

fn check_mutation_schema(
    headers: &MutationHeaders<'_>,
    current: Option<&BillingRule>,
    replacement: Option<&Value>,
) -> AppResult<bool> {
    // A present but unknown version cannot be downgraded by either client protocol.
    let current_config = current.and_then(|r| serde_json::from_str::<Value>(&r.extended_config).ok());
    let current_v2 = payload_is_v2(current_config.as_ref()).map_err(|_| editor_conflict())?;
    let incoming_v2 = payload_is_v2(replacement)?;
    check_schema_protocol(
        headers.v2,
        current_v2,
        replacement.is_some(),
        incoming_v2,
        !(current_v2 || incoming_v2) || v2_writes_enabled(),
    )?;
    if let Some(config) = replacement {
        if incoming_v2 {
            validate_v2_time_multiplier_config(config).map_err(AppError::BadRequest)?;
        } else {
            check_unversioned_schedule_fields(current_config.as_ref(), config)?;
        }
    }
    Ok(current_v2)
}

async fn read_rule_snapshot(
    state: &AppState,
    conn: &mut sqlx::PgConnection,
    id: i64,
    lock: bool,
) -> AppResult<Option<RuleSnapshot>> {
    let sql = if lock {
        "SELECT br.*, to_jsonb(br) AS revision_source FROM billing_rules br WHERE br.id = ? FOR UPDATE"
    } else {
        "SELECT br.*, to_jsonb(br) AS revision_source FROM billing_rules br WHERE br.id = ?"
    };
    Ok(sqlx::query_as(&state.db.format_query(sql))
        .bind(id)
        .fetch_optional(conn)
        .await?)
}

async fn lock_rule_for_edit(
    state: &AppState,
    conn: &mut sqlx::PgConnection,
    id: i64,
    headers: &MutationHeaders<'_>,
) -> AppResult<Option<BillingRule>> {
    let snapshot = read_rule_snapshot(state, conn, id, true).await?;
    match snapshot {
        Some(snapshot) => {
            if headers.v2 {
                headers.check_revision(&snapshot.revision()?)?;
            }
            Ok(Some(snapshot.rule))
        }
        None if headers.v2 => Err(editor_conflict()),
        None => Ok(None),
    }
}

pub async fn list_rules(
    State(state): State<Arc<AppState>>,
) -> AppResult<Json<Vec<VersionedBillingRule>>> {
    let plugin_enabled: i32 = sqlx::query_scalar(
        "SELECT CAST(is_enabled AS INTEGER) FROM plugins WHERE name = 'volcengine_enhance' LIMIT 1",
    )
    .fetch_optional(&state.db.pool)
    .await?
    .unwrap_or(0);

    let query_str = if plugin_enabled == 1 {
        "SELECT br.*, to_jsonb(br) AS revision_source FROM billing_rules br ORDER BY br.sort_order DESC, br.id DESC"
    } else {
        "SELECT br.*, to_jsonb(br) AS revision_source FROM billing_rules br WHERE br.name NOT ILIKE '%MediaKit%' ORDER BY br.sort_order DESC, br.id DESC"
    };

    let rules: Vec<RuleSnapshot> = sqlx::query_as(&state.db.format_query(query_str))
        .fetch_all(&state.db.pool)
        .await?;
    Ok(Json(
        rules.into_iter().map(RuleSnapshot::into_api).collect::<AppResult<_>>()?,
    ))
}

pub async fn create_rule(
    State(state): State<Arc<AppState>>,
    request_headers: HeaderMap,
    Json(mut req): Json<CreateBillingRuleRequest>,
) -> AppResult<Json<VersionedBillingRule>> {
    let headers = MutationHeaders::read(&request_headers)?;
    if headers.revision.is_some() {
        return Err(editor_conflict());
    }
    check_mutation_schema(&headers, None, req.extended_config.as_ref())?;
    req.name = req.name.trim().to_string();

    if req.name.is_empty() {
        return Err(crate::error::AppError::BadRequest(
            "规则名称不能为空".to_string(),
        ));
    }

    let pricing_tiers_str = serde_json::to_string(&req.pricing_tiers.unwrap_or_default())
        .unwrap_or_else(|_| "[]".to_string());
    let extended_config_str = serde_json::to_string(&req.extended_config.unwrap_or_default())
        .unwrap_or_else(|_| "{}".to_string());
    let mut tx = state.db.pool.begin().await?;

    let exists: Option<i64> = sqlx::query_scalar(
        &state
            .db
            .format_query("SELECT id FROM billing_rules WHERE name = ?"),
    )
    .bind(&req.name)
    .fetch_optional(&mut *tx)
    .await?;

    if exists.is_some() {
        return Err(crate::error::AppError::Conflict(
            "该费用规则名称已存在".to_string(),
        ));
    }

    let mut pid_val = req.pid.as_ref().map(|s| s.trim()).unwrap_or("").to_string();
    if pid_val.is_empty() {
        use rand::Rng;
        loop {
            let temp_pid = format!("6{:04}", rand::thread_rng().gen_range(0..10000));
            let exists: Option<i64> = sqlx::query_scalar(
                &state
                    .db
                    .format_query("SELECT id FROM billing_rules WHERE pid = ?"),
            )
            .bind(&temp_pid)
            .fetch_optional(&mut *tx)
            .await?;
            if exists.is_none() {
                pid_val = temp_pid;
                break;
            }
        }
    } else {
        if pid_val.len() != 5 || !pid_val.chars().all(|c| c.is_ascii_digit()) {
            return Err(crate::error::AppError::BadRequest(
                "计费规则 PID 必须是 5 位数字字符串".to_string(),
            ));
        }
        if !pid_val.starts_with('6') {
            return Err(crate::error::AppError::BadRequest(
                "手动添加的计费规则 PID 必须是以 6 开头".to_string(),
            ));
        }
        let exists: Option<i64> = sqlx::query_scalar(
            &state
                .db
                .format_query("SELECT id FROM billing_rules WHERE pid = ?"),
        )
        .bind(&pid_val)
        .fetch_optional(&mut *tx)
        .await?;
        if exists.is_some() {
            return Err(crate::error::AppError::Conflict(
                "计费规则 PID 已存在".to_string(),
            ));
        }
    }

    let id_i64 = sqlx::query(
        &state.db.format_query(r#"INSERT INTO billing_rules 
            (name, billing_type, prompt_rate, completion_rate, cached_rate, claude_cache_creation_rate, claude_cache_read_rate, fixed_rate, duration_rate, billing_rule, pricing_tiers, extended_config, is_active, pid, provider_id, type_id, pricing_type, sort_order) 
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id"#)
    )
    .bind(&req.name)
    .bind(&req.billing_type)
    .bind(req.prompt_rate)
    .bind(req.completion_rate)
    .bind(req.cached_rate)
    .bind(req.claude_cache_creation_rate)
    .bind(req.claude_cache_read_rate)
    .bind(req.fixed_rate)
    .bind(req.duration_rate)
    .bind(&req.billing_rule)
    .bind(&pricing_tiers_str)
    .bind(&extended_config_str)
    .bind(req.is_active)
    .bind(&pid_val)
    .bind(req.provider_id)
    .bind(req.type_id)
    .bind(&req.pricing_type)
    .bind(req.sort_order.unwrap_or(0))
    .fetch_one(&mut *tx)
    .await?
    .get::<i64, _>("id");

    let rule = read_rule_snapshot(&state, &mut tx, id_i64, false)
        .await?
        .ok_or(AppError::Database(sqlx::Error::RowNotFound))?
        .into_api()?;
    tx.commit().await?;

    crate::api::plugins::notify_marketplace_data_changed(&state).await;

    Ok(Json(rule))
}

pub async fn update_rule(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    request_headers: HeaderMap,
    Json(mut req): Json<UpdateBillingRuleRequest>,
) -> AppResult<Json<VersionedBillingRule>> {
    let headers = MutationHeaders::read(&request_headers)?;
    let mut tx = state.db.pool.begin().await?;
    let current = lock_rule_for_edit(&state, &mut tx, id, &headers)
        .await?
        .ok_or_else(|| AppError::NotFound("计费规则不存在".to_string()))?;
    check_mutation_schema(&headers, Some(&current), req.extended_config.as_ref())?;

    if let Some(name) = &mut req.name {
        *name = name.trim().to_string();
        if name.is_empty() {
            return Err(crate::error::AppError::BadRequest(
                "规则名称不能为空".to_string(),
            ));
        }
        let exists: Option<i64> = sqlx::query_scalar(
            &state
                .db
                .format_query("SELECT id FROM billing_rules WHERE name = ? AND id != ?"),
        )
        .bind(&*name)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        if exists.is_some() {
            return Err(crate::error::AppError::Conflict(
                "规则名称已经被占用".to_string(),
            ));
        }
        sqlx::query(
            &state
                .db
                .format_query("UPDATE billing_rules SET name = ? WHERE id = ?"),
        )
        .bind(&*name)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }

    if let Some(val) = &req.billing_type {
        sqlx::query(
            &state
                .db
                .format_query("UPDATE billing_rules SET billing_type = ? WHERE id = ?"),
        )
        .bind(val)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }
    if let Some(val) = req.prompt_rate {
        sqlx::query(
            &state
                .db
                .format_query("UPDATE billing_rules SET prompt_rate = ? WHERE id = ?"),
        )
        .bind(val)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }
    if let Some(val) = req.completion_rate {
        sqlx::query(
            &state
                .db
                .format_query("UPDATE billing_rules SET completion_rate = ? WHERE id = ?"),
        )
        .bind(val)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }
    if let Some(val) = req.cached_rate {
        sqlx::query(
            &state
                .db
                .format_query("UPDATE billing_rules SET cached_rate = ? WHERE id = ?"),
        )
        .bind(val)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }
    if let Some(val) = req.claude_cache_creation_rate {
        sqlx::query(
            &state.db.format_query(
                "UPDATE billing_rules SET claude_cache_creation_rate = ? WHERE id = ?",
            ),
        )
        .bind(val)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }
    if let Some(val) = req.claude_cache_read_rate {
        sqlx::query(
            &state
                .db
                .format_query("UPDATE billing_rules SET claude_cache_read_rate = ? WHERE id = ?"),
        )
        .bind(val)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }
    if let Some(val) = req.fixed_rate {
        sqlx::query(
            &state
                .db
                .format_query("UPDATE billing_rules SET fixed_rate = ? WHERE id = ?"),
        )
        .bind(val)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }
    if let Some(val) = req.duration_rate {
        sqlx::query(
            &state
                .db
                .format_query("UPDATE billing_rules SET duration_rate = ? WHERE id = ?"),
        )
        .bind(val)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }
    if let Some(val) = &req.billing_rule {
        sqlx::query(
            &state
                .db
                .format_query("UPDATE billing_rules SET billing_rule = ? WHERE id = ?"),
        )
        .bind(val)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }
    if let Some(val) = &req.pricing_tiers {
        let str_val = serde_json::to_string(val).unwrap_or_else(|_| "[]".to_string());
        sqlx::query(
            &state
                .db
                .format_query("UPDATE billing_rules SET pricing_tiers = ? WHERE id = ?"),
        )
        .bind(&str_val)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }
    if let Some(val) = &req.extended_config {
        let str_val = serde_json::to_string(val).unwrap_or_else(|_| "{}".to_string());
        sqlx::query(
            &state
                .db
                .format_query("UPDATE billing_rules SET extended_config = ? WHERE id = ?"),
        )
        .bind(&str_val)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }
    if let Some(active) = req.is_active {
        sqlx::query(
            &state
                .db
                .format_query("UPDATE billing_rules SET is_active = ? WHERE id = ?"),
        )
        .bind(active)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }
    if let Some(pid) = &req.pid {
        let trimmed_pid = pid.trim().to_string();
        if trimmed_pid.is_empty() {
            return Err(crate::error::AppError::BadRequest(
                "计费规则 PID 不能为空".to_string(),
            ));
        }
        if trimmed_pid.len() != 5 || !trimmed_pid.chars().all(|c| c.is_ascii_digit()) {
            return Err(crate::error::AppError::BadRequest(
                "计费规则 PID 必须是 5 位数字字符串".to_string(),
            ));
        }
        if current.is_system == 1 {
            if !trimmed_pid.starts_with('7') {
                return Err(crate::error::AppError::BadRequest(
                    "系统计费规则 PID 必须是以 7 开头".to_string(),
                ));
            }
        } else {
            if !trimmed_pid.starts_with('6') {
                return Err(crate::error::AppError::BadRequest(
                    "手动添加的计费规则 PID 必须是以 6 开头".to_string(),
                ));
            }
        }
        let exists: Option<i64> = sqlx::query_scalar(
            &state
                .db
                .format_query("SELECT id FROM billing_rules WHERE pid = ? AND id != ?"),
        )
        .bind(&trimmed_pid)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        if exists.is_some() {
            return Err(crate::error::AppError::Conflict(
                "计费规则 PID 已存在".to_string(),
            ));
        }
        sqlx::query(
            &state
                .db
                .format_query("UPDATE billing_rules SET pid = ? WHERE id = ?"),
        )
        .bind(trimmed_pid)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }
    if let Some(provider_id) = req.provider_id {
        sqlx::query(
            &state
                .db
                .format_query("UPDATE billing_rules SET provider_id = ? WHERE id = ?"),
        )
        .bind(provider_id)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }
    if let Some(type_id) = req.type_id {
        sqlx::query(
            &state
                .db
                .format_query("UPDATE billing_rules SET type_id = ? WHERE id = ?"),
        )
        .bind(type_id)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }
    if let Some(pricing_type) = &req.pricing_type {
        sqlx::query(
            &state
                .db
                .format_query("UPDATE billing_rules SET pricing_type = ? WHERE id = ?"),
        )
        .bind(pricing_type)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }
    if let Some(val) = req.sort_order {
        sqlx::query(
            &state
                .db
                .format_query("UPDATE billing_rules SET sort_order = ? WHERE id = ?"),
        )
        .bind(val)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }

    // Tick the revision even for a no-op; PostgreSQL's transaction-start
    // CURRENT_TIMESTAMP could be older than the preceding writer's timestamp.
    sqlx::query(&state.db.format_query(
        "UPDATE billing_rules SET updated_at = GREATEST(clock_timestamp(), updated_at + INTERVAL '1 microsecond') WHERE id = ?",
    ))
    .bind(id)
    .execute(&mut *tx)
    .await?;

    let rule = read_rule_snapshot(&state, &mut tx, id, false)
        .await?
        .ok_or(AppError::Database(sqlx::Error::RowNotFound))?
        .into_api()?;
    tx.commit().await?;

    crate::api::plugins::notify_marketplace_data_changed(&state).await;

    Ok(Json(rule))
}

pub async fn delete_rule(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    request_headers: HeaderMap,
) -> AppResult<Json<serde_json::Value>> {
    let headers = MutationHeaders::read(&request_headers)?;
    let mut tx = state.db.pool.begin().await?;
    let rule = lock_rule_for_edit(&state, &mut tx, id, &headers).await?;
    check_mutation_schema(&headers, rule.as_ref(), None)?;

    if let Some(r) = rule {
        if r.is_system == 1 {
            return Err(crate::error::AppError::Forbidden(
                "系统内置计费规则不允许删除".to_string(),
            ));
        }
    }

    sqlx::query(
        &state
            .db
            .format_query("DELETE FROM billing_rules WHERE id = ?"),
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        &state
            .db
            .format_query("UPDATE models SET billing_rule_id = NULL WHERE billing_rule_id = ?"),
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    crate::api::plugins::notify_marketplace_data_changed(&state).await;

    Ok(Json(serde_json::json!({ "success": true })))
}

pub struct BillingRuleDefault {
    pub billing_type: &'static str,
    pub prompt_rate: f64,
    pub completion_rate: f64,
    pub cached_rate: f64,
    pub claude_cache_creation_rate: f64,
    pub claude_cache_read_rate: f64,
    pub fixed_rate: f64,
    pub duration_rate: f64,
    pub billing_rule: &'static str,
    pub pricing_tiers: &'static str,
    pub extended_config: &'static str,
}

fn get_default_by_name(name: &str) -> Option<BillingRuleDefault> {
    match name {
        "标准1M万字计费 (1)" => Some(BillingRuleDefault {
            billing_type: "tokens",
            prompt_rate: 1.0,
            completion_rate: 2.0,
            cached_rate: 0.0,
            claude_cache_creation_rate: 0.0,
            claude_cache_read_rate: 0.0,
            fixed_rate: 0.0,
            duration_rate: 0.0,
            billing_rule: "standard",
            pricing_tiers: "[]",
            extended_config: "{}",
        }),
        "单次请求扣费 (0.1)" => Some(BillingRuleDefault {
            billing_type: "requests",
            prompt_rate: 0.0,
            completion_rate: 0.0,
            cached_rate: 0.0,
            claude_cache_creation_rate: 0.0,
            claude_cache_read_rate: 0.0,
            fixed_rate: 0.1,
            duration_rate: 0.0,
            billing_rule: "standard",
            pricing_tiers: "[]",
            extended_config: "{}",
        }),
        "Seedance2.0官方计费" => Some(BillingRuleDefault {
            billing_type: "tokens",
            prompt_rate: 0.0,
            completion_rate: 0.0,
            cached_rate: 0.0,
            claude_cache_creation_rate: 0.0,
            claude_cache_read_rate: 0.0,
            fixed_rate: 0.0,
            duration_rate: 0.0,
            billing_rule: "seedance2.0",
            pricing_tiers: "[]",
            extended_config: r#"{"resolution_rates":{"1080p":{"with_video":31,"without_video":51},"480p":{"with_video":28,"without_video":46},"4k":{"with_video":16,"without_video":26},"720p":{"with_video":28,"without_video":46}}}"#,
        }),
        "Seedance2.0Fast官方计费" => Some(BillingRuleDefault {
            billing_type: "tokens",
            prompt_rate: 0.0,
            completion_rate: 0.0,
            cached_rate: 0.0,
            claude_cache_creation_rate: 0.0,
            claude_cache_read_rate: 0.0,
            fixed_rate: 0.0,
            duration_rate: 0.0,
            billing_rule: "seedance2.0",
            pricing_tiers: "[]",
            extended_config: r#"{"resolution_rates":{"480p":{"with_video":22,"without_video":37},"720p":{"with_video":22,"without_video":37}}}"#,
        }),
        "Seedance2.5官方计费" => Some(BillingRuleDefault {
            billing_type: "tokens",
            prompt_rate: 0.0,
            completion_rate: 0.0,
            cached_rate: 0.0,
            claude_cache_creation_rate: 0.0,
            claude_cache_read_rate: 0.0,
            fixed_rate: 0.0,
            duration_rate: 0.0,
            billing_rule: "seedance2.0",
            pricing_tiers: "[]",
            extended_config: r#"{"enable_time_multipliers":false,"resolution_rates":{"480p":{"with_video":42,"without_video":70},"720p":{"with_video":42,"without_video":70}},"time_multipliers":[]}"#,
        }),
        "可灵视频官方计费" => Some(BillingRuleDefault {
            billing_type: "duration",
            prompt_rate: 0.0,
            completion_rate: 0.0,
            cached_rate: 0.0,
            claude_cache_creation_rate: 0.0,
            claude_cache_read_rate: 0.0,
            fixed_rate: 0.0,
            duration_rate: 0.10,
            billing_rule: "kling_video",
            pricing_tiers: "[]",
            extended_config: r#"{"mode_multipliers":{"std":1.0,"pro":1.33,"4k":2.0},"sound_multipliers":{"off":1.0,"on":1.5}}"#,
        }),
        "可灵V3-Omni视频计费" => Some(BillingRuleDefault {
            billing_type: "duration",
            prompt_rate: 0.0,
            completion_rate: 0.0,
            cached_rate: 0.0,
            claude_cache_creation_rate: 0.0,
            claude_cache_read_rate: 0.0,
            fixed_rate: 0.0,
            duration_rate: 0.60,
            billing_rule: "kling_video",
            pricing_tiers: "[]",
            extended_config: r#"{"price_table":{"std|off|no":0.6,"std|on|no":0.8,"std|off|yes":0.9,"pro|off|no":0.8,"pro|on|no":1.0,"pro|off|yes":1.2,"4k|off|no":3.0,"4k|on|no":3.0,"4k|off|yes":3.0},"enable_mode":true,"enable_sound":true,"enable_video_ref":true}"#,
        }),
        "可灵Video-O1视频计费" => Some(BillingRuleDefault {
            billing_type: "duration",
            prompt_rate: 0.0,
            completion_rate: 0.0,
            cached_rate: 0.0,
            claude_cache_creation_rate: 0.0,
            claude_cache_read_rate: 0.0,
            fixed_rate: 0.0,
            duration_rate: 0.60,
            billing_rule: "kling_video",
            pricing_tiers: "[]",
            extended_config: r#"{"price_table":{"std|off|no":0.6,"std|off|yes":0.9,"pro|off|no":0.8,"pro|off|yes":1.2},"enable_mode":true,"enable_sound":false,"enable_video_ref":true}"#,
        }),
        "可灵V3视频计费" => Some(BillingRuleDefault {
            billing_type: "duration",
            prompt_rate: 0.0,
            completion_rate: 0.0,
            cached_rate: 0.0,
            claude_cache_creation_rate: 0.0,
            claude_cache_read_rate: 0.0,
            fixed_rate: 0.0,
            duration_rate: 0.60,
            billing_rule: "kling_video",
            pricing_tiers: "[]",
            extended_config: r#"{"price_table":{"std|off|no":0.6,"std|on|no":0.9,"pro|off|no":0.8,"pro|on|no":1.2,"4k|off|no":3.0,"4k|on|no":3.0},"enable_mode":true,"enable_sound":true,"enable_video_ref":false}"#,
        }),
        "语音合成按字符计费 (2.8元/万字符)" => Some(BillingRuleDefault {
            billing_type: "requests",
            prompt_rate: 0.0,
            completion_rate: 0.0,
            cached_rate: 0.0,
            claude_cache_creation_rate: 0.0,
            claude_cache_read_rate: 0.0,
            fixed_rate: 2.8,
            duration_rate: 0.0,
            billing_rule: "characters",
            pricing_tiers: "[]",
            extended_config: "{}",
        }),
        "文本向量标准计费" => Some(BillingRuleDefault {
            billing_type: "tokens",
            prompt_rate: 0.7,
            completion_rate: 0.0,
            cached_rate: 0.0,
            claude_cache_creation_rate: 0.0,
            claude_cache_read_rate: 0.0,
            fixed_rate: 0.0,
            duration_rate: 0.0,
            billing_rule: "standard",
            pricing_tiers: "[]",
            extended_config: "{}",
        }),
        "排序模型多模态计费" => Some(BillingRuleDefault {
            billing_type: "tokens",
            prompt_rate: 0.35,
            completion_rate: 0.0,
            cached_rate: 0.0,
            claude_cache_creation_rate: 0.0,
            claude_cache_read_rate: 0.0,
            fixed_rate: 0.0,
            duration_rate: 0.0,
            billing_rule: "multimodal",
            pricing_tiers: "[]",
            extended_config: r#"{"image_prompt_rate": 0.35}"#,
        }),
        "火山 MediaKit 官方视频超分计费" => Some(BillingRuleDefault {
            billing_type: "duration",
            prompt_rate: 0.0,
            completion_rate: 0.0,
            cached_rate: 0.0,
            claude_cache_creation_rate: 0.0,
            claude_cache_read_rate: 0.0,
            fixed_rate: 0.0,
            duration_rate: 0.20,
            billing_rule: "video_quality",
            pricing_tiers: r#"[{"resolution":"720p","fps_range":"<=30","rate":0.10,"enabled":true},{"resolution":"720p","fps_range":">30","rate":0.15,"enabled":true},{"resolution":"1080p","fps_range":"<=30","rate":0.20,"enabled":true},{"resolution":"1080p","fps_range":">30","rate":0.30,"enabled":true},{"resolution":"4k","fps_range":"<=30","rate":0.50,"enabled":true},{"resolution":"4k","fps_range":">30","rate":0.80,"enabled":true}]"#,
            extended_config: "{}",
        }),
        "火山 MediaKit 视频画质增强 (标准版)" => Some(BillingRuleDefault {
            billing_type: "duration",
            prompt_rate: 0.0,
            completion_rate: 0.0,
            cached_rate: 0.0,
            claude_cache_creation_rate: 0.0,
            claude_cache_read_rate: 0.0,
            fixed_rate: 0.0,
            duration_rate: 0.0125,
            billing_rule: "video_quality",
            pricing_tiers: r#"[{"resolution":"720p","fps_range":"<=30","rate":0.0125,"enabled":true},{"resolution":"720p","fps_range":">30","rate":0.025,"enabled":true},{"resolution":"1080p","fps_range":"<=30","rate":0.025,"enabled":true},{"resolution":"1080p","fps_range":">30","rate":0.05,"enabled":true},{"resolution":"2k","fps_range":"<=30","rate":0.05,"enabled":true},{"resolution":"2k","fps_range":">30","rate":0.10,"enabled":true},{"resolution":"4k","fps_range":"<=30","rate":0.10,"enabled":true},{"resolution":"4k","fps_range":">30","rate":0.20,"enabled":true}]"#,
            extended_config: "{}",
        }),
        "火山 MediaKit 视频画质增强 (专业版)" => Some(BillingRuleDefault {
            billing_type: "duration",
            prompt_rate: 0.0,
            completion_rate: 0.0,
            cached_rate: 0.0,
            claude_cache_creation_rate: 0.0,
            claude_cache_read_rate: 0.0,
            fixed_rate: 0.0,
            duration_rate: 0.125,
            billing_rule: "video_quality",
            pricing_tiers: r#"[{"resolution":"720p","fps_range":"<=30","rate":0.125,"enabled":true},{"resolution":"720p","fps_range":">30","rate":0.25,"enabled":true},{"resolution":"1080p","fps_range":"<=30","rate":0.25,"enabled":true},{"resolution":"1080p","fps_range":">30","rate":0.50,"enabled":true},{"resolution":"2k","fps_range":"<=30","rate":0.50,"enabled":true},{"resolution":"2k","fps_range":">30","rate":1.00,"enabled":true},{"resolution":"4k","fps_range":"<=30","rate":1.00,"enabled":true},{"resolution":"4k","fps_range":">30","rate":2.00,"enabled":true}]"#,
            extended_config: "{}",
        }),
        "火山 MediaKit 视频画质增强 (极速版)" => Some(BillingRuleDefault {
            billing_type: "duration",
            prompt_rate: 0.0,
            completion_rate: 0.0,
            cached_rate: 0.0,
            claude_cache_creation_rate: 0.0,
            claude_cache_read_rate: 0.0,
            fixed_rate: 0.0,
            duration_rate: 0.00333333,
            billing_rule: "video_quality",
            pricing_tiers: r#"[{"resolution":"720p","fps_range":"<=30","rate":0.00333333,"enabled":true},{"resolution":"720p","fps_range":">30","rate":0.00666667,"enabled":true},{"resolution":"1080p","fps_range":"<=30","rate":0.00666667,"enabled":true},{"resolution":"1080p","fps_range":">30","rate":0.01333333,"enabled":true},{"resolution":"2k","fps_range":"<=30","rate":0.01333333,"enabled":true},{"resolution":"2k","fps_range":">30","rate":0.02666667,"enabled":true},{"resolution":"4k","fps_range":"<=30","rate":0.02666667,"enabled":true},{"resolution":"4k","fps_range":">30","rate":0.05333333,"enabled":true}]"#,
            extended_config: "{}",
        }),
        "火山 MediaKit 视频画质增强 (大模型版)" => Some(BillingRuleDefault {
            billing_type: "duration",
            prompt_rate: 0.0,
            completion_rate: 0.0,
            cached_rate: 0.0,
            claude_cache_creation_rate: 0.0,
            claude_cache_read_rate: 0.0,
            fixed_rate: 0.0,
            duration_rate: 0.04166667,
            billing_rule: "video_quality",
            pricing_tiers: r#"[{"resolution":"720p","fps_range":"<=30","rate":0.04166667,"enabled":true},{"resolution":"720p","fps_range":">30","rate":0.08333333,"enabled":true},{"resolution":"1080p","fps_range":"<=30","rate":0.08333333,"enabled":true},{"resolution":"1080p","fps_range":">30","rate":0.16666667,"enabled":true}]"#,
            extended_config: "{}",
        }),
        "火山 MediaKit 视频字幕擦除 (标准版)" => Some(BillingRuleDefault {
            billing_type: "duration",
            prompt_rate: 0.0,
            completion_rate: 0.0,
            cached_rate: 0.0,
            claude_cache_creation_rate: 0.0,
            claude_cache_read_rate: 0.0,
            fixed_rate: 0.0,
            duration_rate: 0.00666667,
            billing_rule: "standard",
            pricing_tiers: "[]",
            extended_config: "{}",
        }),
        "火山 MediaKit 视频字幕擦除 (精细版)" => Some(BillingRuleDefault {
            billing_type: "duration",
            prompt_rate: 0.0,
            completion_rate: 0.0,
            cached_rate: 0.0,
            claude_cache_creation_rate: 0.0,
            claude_cache_read_rate: 0.0,
            fixed_rate: 0.0,
            duration_rate: 0.01666667,
            billing_rule: "standard",
            pricing_tiers: "[]",
            extended_config: "{}",
        }),
        _ => None,
    }
}

pub async fn restore_default_rule(
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    request_headers: HeaderMap,
) -> AppResult<Json<VersionedBillingRule>> {
    let headers = MutationHeaders::read(&request_headers)?;
    let mut tx = state.db.pool.begin().await?;
    let current = lock_rule_for_edit(&state, &mut tx, id, &headers)
        .await?
        .ok_or_else(|| AppError::NotFound("计费规则不存在".to_string()))?;
    let current_v2 = check_mutation_schema(&headers, Some(&current), None)?;

    if current.is_system != 1 {
        return Err(crate::error::AppError::BadRequest(
            "仅系统计费规则支持恢复默认".to_string(),
        ));
    }

    let default_val = match get_default_by_name(&current.name) {
        Some(d) => d,
        None => {
            return Err(crate::error::AppError::BadRequest(
                "未找到该系统计费规则的默认配置数据".to_string(),
            ))
        }
    };
    let default_config = if current_v2 {
        // Explicitly restoring system prices must not reopen the row to stale v1 editors.
        let mut default_config = serde_json::from_str::<Value>(default_val.extended_config)?;
        default_config[SCHEMA_MARKER] = Value::from(2);
        default_config["enable_time_multipliers"] = Value::Bool(false);
        validate_v2_time_multiplier_config(&default_config).map_err(AppError::BadRequest)?;
        serde_json::to_string(&default_config)?
    } else {
        default_val.extended_config.to_string()
    };

    sqlx::query(&state.db.format_query(
        "UPDATE billing_rules SET \
         billing_type = ?, \
         prompt_rate = ?, \
         completion_rate = ?, \
         cached_rate = ?, \
         claude_cache_creation_rate = ?, \
         claude_cache_read_rate = ?, \
         fixed_rate = ?, \
         duration_rate = ?, \
         billing_rule = ?, \
         pricing_tiers = ?, \
         extended_config = ?, \
         updated_at = GREATEST(clock_timestamp(), updated_at + INTERVAL '1 microsecond') \
         WHERE id = ?",
    ))
    .bind(default_val.billing_type)
    .bind(default_val.prompt_rate)
    .bind(default_val.completion_rate)
    .bind(default_val.cached_rate)
    .bind(default_val.claude_cache_creation_rate)
    .bind(default_val.claude_cache_read_rate)
    .bind(default_val.fixed_rate)
    .bind(default_val.duration_rate)
    .bind(default_val.billing_rule)
    .bind(default_val.pricing_tiers)
    .bind(default_config)
    .bind(id)
    .execute(&mut *tx)
    .await?;

    let rule = read_rule_snapshot(&state, &mut tx, id, false)
        .await?
        .ok_or(AppError::Database(sqlx::Error::RowNotFound))?
        .into_api()?;
    tx.commit().await?;

    crate::api::plugins::notify_marketplace_data_changed(&state).await;

    Ok(Json(rule))
}

#[cfg(test)]
mod billing_editor_fence_tests {
    use super::*;
    use axum::http::HeaderValue;
    use serde_json::json;

    #[test]
    fn protocol_and_revision_are_checked_without_treating_unknown_as_legacy() {
        let mut headers = HeaderMap::new();
        assert!(!MutationHeaders::read(&headers).unwrap().v2);
        headers.insert(RULE_REVISION, HeaderValue::from_static("revision-from-list"));
        assert!(matches!(MutationHeaders::read(&headers), Err(AppError::Conflict(_))));
        headers.insert(EDITOR_PROTOCOL, HeaderValue::from_static("2"));
        let parsed = MutationHeaders::read(&headers).unwrap();
        assert!(parsed.v2);
        assert!(parsed.check_revision("revision-from-list").is_ok());
        assert!(matches!(parsed.check_revision("changed-row"), Err(AppError::Conflict(_))));
        headers.remove(RULE_REVISION);
        assert!(MutationHeaders::read(&headers).unwrap().check_revision("changed-row").is_err());
        headers.append(EDITOR_PROTOCOL, HeaderValue::from_static("2"));
        assert!(MutationHeaders::read(&headers).is_err());
        headers.insert(EDITOR_PROTOCOL, HeaderValue::from_static("3"));
        assert!(MutationHeaders::read(&headers).is_err());
    }

    #[test]
    fn old_editor_cannot_write_create_delete_or_restore_a_v2_rule() {
        assert!(check_schema_protocol(false, false, true, false, false).is_ok());
        assert!(check_schema_protocol(true, false, true, false, false).is_ok());
        assert!(matches!(check_schema_protocol(false, false, true, true, true), Err(AppError::Conflict(_))));
        assert!(matches!(check_schema_protocol(false, true, true, false, true), Err(AppError::Conflict(_))));
        assert!(matches!(check_schema_protocol(false, true, false, false, true), Err(AppError::Conflict(_))));
    }

    #[test]
    fn runtime_flag_gates_advanced_mutations_and_marker_is_sticky() {
        assert!(matches!(check_schema_protocol(true, false, true, true, false), Err(AppError::Conflict(_))));
        assert!(matches!(check_schema_protocol(true, true, false, false, false), Err(AppError::Conflict(_))));
        assert!(matches!(check_schema_protocol(true, true, true, false, true), Err(AppError::Conflict(_))));
        assert!(check_schema_protocol(true, true, false, false, true).is_ok());
        assert!(check_schema_protocol(true, true, true, true, true).is_ok());
        assert!(check_schema_protocol(true, false, true, true, true).is_ok());
    }

    #[test]
    fn marker_must_be_numeric_two_and_legacy_extras_can_only_be_preserved_or_removed() {
        let legacy = json!({"enable_time_multipliers": true, "invert_time_multipliers": true, "time_multipliers": [{
            "start": "09:00", "end": "12:00", "multiplier": 0.5, "days": [1]
        }]});
        assert!(!payload_is_v2(Some(&legacy)).unwrap());
        assert!(payload_is_v2(Some(&json!({"time_multiplier_schema_version": 2}))).unwrap());
        assert!(payload_is_v2(Some(&json!({"time_multiplier_schema_version": "2"}))).is_err());
        assert!(payload_is_v2(Some(&json!({"time_multiplier_schema_version": null}))).is_err());
        assert!(check_unversioned_schedule_fields(Some(&legacy), &legacy).is_ok());
        assert!(check_unversioned_schedule_fields(None, &legacy).is_err());
        assert!(check_unversioned_schedule_fields(Some(&legacy), &json!({"time_multipliers": [{"start": "09:00", "end": "12:00", "multiplier": 0.5}]})).is_ok());
        assert!(check_unversioned_schedule_fields(Some(&legacy), &json!({"time_multipliers": [{"start": "09:00", "end": "12:00", "multiplier": 0.5, "days": [2]}]})).is_err());
    }

    #[test]
    fn revision_digests_the_complete_row_and_preserves_submillisecond_change() {
        let row = json!({"id": 1, "prompt_rate": 1, "extended_config": "{}", "updated_at": "2026-12-14T00:00:00.123001+00:00"});
        let mut changed = row.clone();
        changed["updated_at"] = json!("2026-12-14T00:00:00.123002+00:00");
        let revision = revision_of(&row).unwrap();
        assert_eq!(revision.len(), 64);
        assert_ne!(revision, revision_of(&changed).unwrap());
        changed = row.clone();
        changed["extended_config"] = json!("{\"time_multiplier_schema_version\":2}");
        assert_ne!(revision, revision_of(&changed).unwrap());
    }
}

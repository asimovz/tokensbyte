/*
 * tokensbyte opensource
 * (c) 2026 tokensbyte.ai
 * @copyright      Copyright netbcloud/wstianxia
 * @license        MIT (https://www.tokensbyte.ai/)
 */

//! 统一转发规则解析器
//! 所有 relay 端点（聊天/图片/视频）共用此模块，根据模型绑定的转发规则
//! 自动决定：上游 URL 路径 / 请求体格式 / 鉴权方式。

use super::url_utils::join_url;
use crate::error::{AppError, AppResult};
use crate::AppState;
use std::collections::HashMap;

// ── 解析后的转发配置 ──────────────────────────────────────────

/// 转发规则解析结果
#[derive(Debug, Clone)]
pub struct ResolvedForward {
    /// 目标协议类型: "openai", "volcengine", "volcengine_chat", "gemini", "gemini_image", "anthropic", "kling", "kling_video", "jimeng_image", "jimeng_video", "minimax_image", "minimax_video"
    pub target_type: String,
    /// 上游路径 e.g. "/api/v3/chat/completions"
    pub upstream_path: String,
    /// 鉴权方式: "bearer", "query_key", "x-api-key"
    pub auth_type: String,
    /// 是否启用素材 URL→素材ID 自动转换（火山方舟视频素材专用）
    pub asset_convert: bool,
    /// 素材转换使用的插件命名空间（默认 asset_manager，国际版可设为 asset_manager_intl）
    pub asset_convert_ns: String,
    /// 是否启用上游渠道素材转换（与 asset_convert 正交，默认关闭）
    pub upstream_asset_convert: bool,
    /// 上游素材绑定 ID（upstream_asset_bindings.id）。未配置时，视频侧可由
    /// `relay::asset_route::binding_for_preset` 按本次选中渠道的凭证推导（灰度开关内）。
    pub upstream_asset_binding_id: Option<i64>,
    /// ComfyUI 工作流 ID（comfyui_workflows.id）；仅 target_type=comfyui
    pub comfyui_workflow_id: Option<i64>,
    /// ComfyUI 服务节点 ID（comfyui_servers.id）；渠道分组绑定的物理上游
    pub comfyui_server_id: Option<i64>,
    /// 渠道勾选的多个 ComfyUI 节点；提交时按 comfyui_dispatch 选一个
    pub comfyui_server_ids: Vec<i64>,
    /// 多节点调用规则：priority_weight / random / sequential / least_busy
    pub comfyui_dispatch: Option<String>,
    /// 异步任务轮询路径 (可选)，如果规则里配置了则优先使用
    pub poll_path: Option<String>,
    /// 是否启用免审核策略
    pub asset_moderation: bool,
    /// 转发规则 EID（供日志记录，避免二次查库）
    pub eid: String,
    /// 关联的数据库模型唯一标识 (系统内持久不可变的唯一 mid，如 vve-sd/vve-pf 等)
    pub mid: Option<String>,
    /// 是否为级联转发模型（二阶段级联执行）
    pub is_cascade: bool,
    /// 级联：目标 720p 且底座为 480p 时，是否 MediaKit 居中裁成标准 480p；缺省 true（兼容现网）；其它分辨率忽略
    pub crop_480p: bool,
    /// 是否将 content 字段提取为 prompt（针对火山视频某些上游通道特判兼容）
    pub content_to_prompt: bool,
    /// 级联分辨率倍率表（config_json.res_mul）；阶段二：有 usage 则乘入 token，否则乘费用；空表=1.0
    pub res_mul: HashMap<String, f64>,
    /// 级联：目标分辨率 → 增强版本（fast|standard|pro|ai）；ai 仅 720p/1080p/2k；缺 key/非法 → 标准版
    pub res_enhance: HashMap<String, String>,
    /// 级联：目标分辨率 → 阶段一座底分辨率；缺 key / 非法则用默认一级底座
    pub res_base: HashMap<String, String>,
    /// 级联：目标分辨率 → 标准版增强场景（common|ugc|short_series|aigc|old_film）；仅 standard 生效
    pub res_scene: HashMap<String, String>,
    /// 声明式请求体转换指令（config_json.body_transform）；在 target_type 构建完成后按序执行，
    /// 用于在不改代码的情况下适配字段名/结构/类型不一致的上游渠道；空=不转换
    pub body_transform: Vec<BodyTransformOp>,
    /// 渠道分组附加的自定义上游请求头（channels.config.extra_headers）；
    /// 在鉴权头之后追加，受保护键与含换行的名/值由后端跳过
    pub extra_headers: Vec<(String, String)>,
    /// Seed-TTS 3.0 的缺省音色（config_json.default_voice）；请求未传 voice 时使用。
    /// 音色走 URL 路径而非 body，因此路径必须带 `${voice}` 占位符
    pub default_voice: String,
}

/// body_transform 声明式请求体转换指令（对应 config_json.body_transform 数组元素）。
///
/// 支持的操作（op）：
/// - `rename`   : from → to 移动字段（删源），路径支持点号嵌套，如 "a.b"
/// - `move`     : 同 rename，但目标已存在对象时执行合并而非覆盖，适合整体搬入嵌套结构（如 content → metadata.content）
/// - `template` : 用模板字符串（`${字段名}` 引用任意点路径字段）生成字符串写入 to；
///                remove_sources 缺省 true：合并后删除模板引用的源字段；目标已存在时不覆盖、也不删源字段，防止丢参；空引用占位符转为空串，若结果全空则不写入
/// - `cast`     : field 字段做类型转换（to_type: "string" | "number" | "int" | "bool"），字符串数字可互转；转换失败保持原值不变；field 缺省时回退用 from（与 move 共用 from 的写法兼容）
/// - `set`      : 无条件写入字面值 value 到 field（点路径），字段不存在时自动创建中间层；value 可为 null
/// - `default`  : 仅当 field 不存在（或为 null）时写入 value，存在则跳过；适合给上游补默认参数；field 缺省时回退用 from
/// - `delete`   : 删除 field 字段（点路径），支持清理嵌套字段；field 缺省时回退用 from（如 {"op":"delete","from":"resolution"}）
///
/// 指令按数组顺序依次执行；路径均支持点号嵌套（如 "metadata.content"），
/// 中间层级不存在时自动创建。任意指令缺少必要字段时跳过该条，不报错。
#[derive(Debug, Clone, Default)]
pub struct BodyTransformOp {
    /// 操作类型: rename / move / template / cast / set / default / delete
    pub op: String,
    /// 源字段路径（点分隔）；rename / move 必填；delete / cast / set / default 缺省 field 时的回退
    pub from: Option<String>,
    /// 目标字段路径（点分隔）；rename / move / template 必填
    pub to: Option<String>,
    /// 目标/操作字段路径（点分隔）；cast / set / default / delete 使用，缺省时回退 from
    pub field: Option<String>,
    /// 模板字符串，`${字段名}` 引用请求体字段（支持点路径）；template 必填；源字段缺失时占位符渲染为空串；模板结果全空时不写入目标，避免产出空值参数导致上游报错；目标已存在时不覆盖，保证不丢参（如需强制覆盖可先 delete 再 template）
    pub template: Option<String>,
    /// 字面值；set / default 使用；可为任意 JSON 类型（含 null，此时写入 JSON null 字面值）；以 `value` 键是否存在判断（区分"值为 null"和"未提供 value"）
    pub value: Option<serde_json::Value>,
    /// 转换目标类型: "string" / "number" / "int" / "bool"；cast 必填；"int" 与 "number" 语义一致（先整数后浮点解析）
    pub to_type: Option<String>,
    /// template 专用：合并后是否删除模板引用的源字段；缺省 true（显式 false 可保留源字段）
    pub remove_sources: Option<bool>,
}

impl Default for ResolvedForward {
    fn default() -> Self {
        Self {
            target_type: "openai".to_string(),
            upstream_path: String::new(),
            auth_type: "bearer".to_string(),
            asset_convert: false,
            asset_convert_ns: "asset_manager".to_string(),
            upstream_asset_convert: false,
            upstream_asset_binding_id: None,
            comfyui_workflow_id: None,
            comfyui_server_id: None,
            comfyui_server_ids: Vec::new(),
            comfyui_dispatch: None,
            poll_path: None,
            asset_moderation: false,
            eid: String::new(),
            mid: None,
            is_cascade: false,
            crop_480p: true,
            content_to_prompt: false,
            res_mul: HashMap::new(),
            res_enhance: HashMap::new(),
            res_base: HashMap::new(),
            res_scene: HashMap::new(),
            body_transform: Vec::new(),
            extra_headers: Vec::new(),
            default_voice: String::new(),
        }
    }
}

/// 按目标分辨率查级联倍率；无表/无 key/非法值 → 1.0
pub fn lookup_res_mul(map: &HashMap<String, f64>, resolution: &str) -> f64 {
    let key = normalize_res_mul_key(resolution);
    map.get(&key).copied().filter(|&v| v > 0.0).unwrap_or(1.0)
}

fn scale_json_num_field(
    obj: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    mult: f64,
) {
    let Some(v) = obj.get_mut(key) else { return };
    let Some(n) = v.as_i64() else { return };
    if n != 0 {
        *v = serde_json::json!(((n as f64) * mult).round() as i64);
    }
}

fn scale_usage_token_object(obj: &mut serde_json::Map<String, serde_json::Value>, mult: f64) {
    for key in [
        "prompt_tokens",
        "completion_tokens",
        "total_tokens",
        "input_tokens",
        "output_tokens",
        "image_tokens",
    ] {
        scale_json_num_field(obj, key, mult);
    }
}

/// 级联阶段二：放大响应中的 usage token（返回 / 落库 / 结算共用）
pub fn scale_usage_in_json(root: &mut serde_json::Value, mult: f64) {
    if (mult - 1.0).abs() <= 1e-9 {
        return;
    }
    for ptr in ["/usage", "/data/usage"] {
        if let Some(serde_json::Value::Object(obj)) = root.pointer_mut(ptr) {
            scale_usage_token_object(obj, mult);
        }
    }
}

fn normalize_res_mul_key(resolution: &str) -> String {
    let s = resolution.trim().to_lowercase();
    match s.as_str() {
        "480" | "480p" => "480p".to_string(),
        "720" | "720p" => "720p".to_string(),
        "1080" | "1080p" => "1080p".to_string(),
        "2k" | "2kp" => "2k".to_string(),
        "4k" | "4kp" => "4k".to_string(),
        _ => s,
    }
}

fn parse_res_mul(config: &serde_json::Value) -> HashMap<String, f64> {
    let Some(obj) = config.get("res_mul").and_then(|v| v.as_object()) else {
        return HashMap::new();
    };
    obj.iter()
        .filter_map(|(k, v)| {
            let rate = v.as_f64().filter(|&r| r > 0.0)?;
            Some((normalize_res_mul_key(k), rate))
        })
        .collect()
}

/// 解析级联字符串映射（res_enhance / res_base / res_scene）；非空值转小写，合法性在 cascade_resolve_* 校验
fn parse_res_str_map(config: &serde_json::Value, field: &str) -> HashMap<String, String> {
    let Some(obj) = config.get(field).and_then(|v| v.as_object()) else {
        return HashMap::new();
    };
    obj.iter()
        .filter_map(|(k, v)| {
            let val = v.as_str()?.trim();
            if val.is_empty() {
                return None;
            }
            Some((normalize_res_mul_key(k), val.to_ascii_lowercase()))
        })
        .collect()
}

// ── 转发规则解析 ──────────────────────────────────────────────

/// 根据模型 ID、请求类别、入口路径，从 DB 查找匹配的转发规则。
///
/// 逻辑：
/// 1. 查 models 表取 forward_rule_ids（JSON 数组如 [1,5,8]）
/// 2. 查 forward_rules 表，筛选 category 匹配且 is_active=1
/// 3. 如果有多条同类别规则，从 config_json.path_rewrite.old 匹配入口路径
/// 4. 找不到 → 返回 None，调用方按 OpenAI 格式透传
/// db_model: 调用方已查询的模型记录（如来自 check_access），避免重复查 models 表。
///           传 None 时内部自行查询。
pub async fn resolve_forward_rule(
    state: &AppState,
    model_id: &str,
    category: &str,
    request_path: &str,
    channel: Option<&crate::models::Channel>,
    db_model: Option<&crate::models::Model>,
    reject_path_mismatch: bool,
) -> AppResult<Option<ResolvedForward>> {
    // 根据模型类别定义标准的 OpenAI 基准路径
    let openai_path = super::proxy::category_endpoint(Some(category));

    // 1. 复用调用方已查询的 Model，或自行查库
    let owned_model;
    let model = if let Some(m) = db_model {
        m
    } else {
        owned_model =
            super::proxy::find_active_model_exact(state, model_id, Some(category), channel).await?;
        match owned_model.as_ref() {
            Some(m) => m,
            None => {
                tracing::info!("[Forward] 未找到模型 模型='{}' 类别={}", model_id, category);
                return Ok(None);
            }
        }
    };

    tracing::info!(
        "[Forward] 命中模型 模型='{}' 真实MID='{}' 类别='{}'",
        model_id,
        model.mid,
        category
    );

    let rule_ids_str = model.forward_rule_ids.as_deref().unwrap_or("[]");
    let rule_ids: Vec<i64> = serde_json::from_str(rule_ids_str).unwrap_or_default();

    // 2. 查所有关联的转发规则
    let mut rules: Vec<crate::models::ForwardRule> = Vec::new();
    if !rule_ids.is_empty() {
        tracing::info!(
            "[Forward] 绑定规则 模型='{}' 规则IDs={:?} 类别={} 路径={}",
            model_id,
            rule_ids,
            category,
            request_path
        );
        let placeholders: Vec<String> = rule_ids.iter().map(|_| "?".to_string()).collect();
        let query_str = format!(
            "SELECT * FROM forward_rules WHERE id IN ({}) AND is_active = 1",
            placeholders.join(",")
        );
        let formatted = state.db.format_query(&query_str);
        let mut q = sqlx::query_as::<_, crate::models::ForwardRule>(&formatted);
        for id in &rule_ids {
            q = q.bind(id);
        }
        rules = q.fetch_all(&state.db.pool).await
            .map_err(|e| AppError::routing_read("forward_rules", e))?;
        if rules.is_empty() {
            tracing::warn!("[Forward] 未找到规则 规则IDs={:?}", rule_ids);
        }
    } else {
        tracing::info!("[Forward] 未绑定规则 模型='{}' (按协议回退)", model_id);
    }

    // 3. 按 category 筛选
    let category_matched: Vec<&crate::models::ForwardRule> =
        rules.iter().filter(|r| r.category == category).collect();

    let candidates = if category_matched.is_empty() {
        rules.iter().collect::<Vec<_>>()
    } else {
        category_matched
    };

    // 4. 按精确度打分匹配：当模型绑定了多条规则时，优先选择与请求路径最精确匹配的规则
    //    评分策略：
    //    3 分 — 请求路径精确匹配 path_rewrite.new（原生厂商路径命中）
    //    2 分 — OpenAI 请求 + 规则为纯透传(old==new)，即不做路径转换的 OpenAI 通道
    //    1 分 — OpenAI 请求 + 规则为转换型(old≠new)，即可接受 OpenAI 入口但会转换路径的厂商规则
    let mut best: Option<&crate::models::ForwardRule> = None;
    let mut best_score: u8 = 0;
    for rule in &candidates {
        if let Ok(config) = serde_json::from_str::<serde_json::Value>(&rule.config_json) {
            let pr = config.get("path_rewrite");
            let old_path = pr
                .and_then(|v| v.get("old"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let new_path = pr
                .and_then(|v| v.get("new"))
                .and_then(|v| v.as_str())
                .unwrap_or("");

            let old_clean = old_path.trim_start_matches('/');
            let new_clean = new_path.trim_start_matches('/');
            let req_clean = request_path.trim_start_matches('/');
            let openai_clean = openai_path.trim_start_matches('/');

            let is_openai_req = req_clean == openai_clean || req_clean.ends_with(openai_clean);
            let rule_supports_openai = old_clean.is_empty()
                || old_clean == openai_clean
                || openai_clean.ends_with(old_clean);

            // 原生路径精确命中 path_rewrite.new（如请求 /api/v3/images/generations 精确匹配火山规则的 new）
            let match_new =
                !new_clean.is_empty() && (req_clean == new_clean || req_clean.ends_with(new_clean));
            // 原生路径匹配 path_rewrite.old
            let match_old =
                !old_clean.is_empty() && (req_clean == old_clean || req_clean.ends_with(old_clean));

            let score = if !is_openai_req && match_new {
                // 非 OpenAI 请求路径精确命中厂商原生 new 路径
                3
            } else if !is_openai_req && match_old {
                // 非 OpenAI 请求路径匹配 old 路径
                3
            } else if is_openai_req && rule_supports_openai && old_clean == new_clean {
                // OpenAI 请求 + 规则为纯透传型（old == new，不做路径转换）
                2
            } else if is_openai_req && rule_supports_openai {
                // OpenAI 请求 + 规则为转换型（old ≠ new，会转发到厂商路径）
                1
            } else {
                0
            };

            if score > best_score {
                best_score = score;
                best = Some(rule);
                if score == 3 {
                    break;
                } // 最高分无需继续遍历
            }
        }
    }
    // 如果未找到与请求路径严格匹配的规则，则拒绝匹配（不再兜底回落到第一条规则）
    let Some(rule) = best else {
        // Only the exact, successfully read model can establish a path mismatch.
        // Never re-query by non-unique model_id or fall back after a failed read.
        if reject_path_mismatch && !rule_ids.is_empty() {
            return Err(AppError::BadRequest(format!(
                "模型 '{}' 不支持当前接口，请检查模型对应的转发规则",
                model_id
            )));
        }
        return Ok(None);
    };

    // 5. 统一通过 parse_forward_config 解析 config_json → ResolvedForward
    //    新增字段只需修改 parse_forward_config，此处无需变动
    let config: serde_json::Value = serde_json::from_str(&rule.config_json).unwrap_or_default();
    let mut resolved = parse_forward_config(&config, &openai_path, &rule.eid, Some(model.mid.clone()));
    // 自定义请求头挂在渠道分组上（HA 子配只覆写 base_url/api_key，config 不变，天然继承）
    if let Some(ch) = channel {
        resolved.extra_headers = ch.extra_headers();
    }
    tracing::info!(
        "[Forward] 命中规则 名称='{}' EID={}: 目标类型={} 上游路径={} 鉴权类型={} \
         素材转换={} 素材命名空间={} 轮询路径={:?} 素材审核={} \
         级联={} 裁剪480={} 提示词转换={} 关联MID='{}'",
        rule.name,
        rule.eid,
        resolved.target_type,
        resolved.upstream_path,
        resolved.auth_type,
        resolved.asset_convert,
        resolved.asset_convert_ns,
        resolved.poll_path,
        resolved.asset_moderation,
        resolved.is_cascade,
        resolved.crop_480p,
        resolved.content_to_prompt,
        model.mid
    );
    Ok(Some(resolved))
}

/// 根据渠道 base_url 修正已解析的 target_type。
/// 当转发规则返回默认的 "openai" 但实际渠道有特殊约束时，覆盖为精确的 target_type。
/// 例如 APIMart（api.apimart.ai）的 size 仅接受比例格式，需识别为 "apimart"。
pub fn refine_target_type(resolved: &mut ResolvedForward, base_url: &str) {
    if resolved.target_type == "openai" {
        let url_lower = base_url.to_lowercase();
        if url_lower.contains("apimart.ai") {
            resolved.target_type = "apimart".to_string();
        }
    }
}

/// 渠道分组选定的插件上游覆盖转发目标；同时统一挂上该分组的自定义请求头。
/// ComfyUI：服务节点即渠道；工作流仅在渠道仍绑定时覆盖，否则保留模型转发规则。
pub fn apply_channel_provider(resolved: &mut ResolvedForward, ch: &crate::models::Channel) {
    apply_comfyui_channel_config(resolved, &ch.provider_type, &ch.config);
    resolved.extra_headers = ch.extra_headers();
}

pub(crate) fn parse_comfyui_server_ids(cfg: &serde_json::Value) -> Vec<i64> {
    let mut ids = Vec::new();
    if let Some(arr) = cfg.get("comfyui_server_ids").and_then(|v| v.as_array()) {
        for v in arr {
            if let Some(id) = v.as_i64().filter(|i| *i > 0) {
                ids.push(id);
            }
        }
    }
    if ids.is_empty() {
        if let Some(id) = cfg.get("comfyui_server_id").and_then(|v| v.as_i64()).filter(|i| *i > 0)
        {
            ids.push(id);
        }
    }
    let mut out = Vec::new();
    for id in ids {
        if !out.contains(&id) {
            out.push(id);
        }
    }
    out
}

fn apply_comfyui_channel_config(resolved: &mut ResolvedForward, provider_type: &str, config: &str) {
    if provider_type != "comfyui" {
        return;
    }
    let cfg = serde_json::from_str::<serde_json::Value>(config).unwrap_or(serde_json::Value::Null);
    let ids = parse_comfyui_server_ids(&cfg);
    let workflow_id = cfg.get("comfyui_workflow_id").and_then(|v| v.as_i64());
    if ids.is_empty() && workflow_id.is_none() {
        return;
    }
    resolved.target_type = "comfyui".to_string();
    resolved.upstream_path = "/prompt".to_string();
    resolved.is_cascade = false;
    if !ids.is_empty() {
        resolved.comfyui_server_id = ids.first().copied();
        resolved.comfyui_server_ids = ids;
    }
    if let Some(wid) = workflow_id {
        resolved.comfyui_workflow_id = Some(wid);
    }
    resolved.comfyui_dispatch = cfg
        .get("comfyui_dispatch")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
}

#[cfg(test)]
mod apply_comfyui_channel_config_tests {
    use super::{apply_comfyui_channel_config, ResolvedForward};

    #[test]
    fn server_node_sets_target_and_keeps_rule_workflow() {
        let mut resolved = ResolvedForward {
            comfyui_workflow_id: Some(9),
            ..Default::default()
        };
        apply_comfyui_channel_config(&mut resolved, "comfyui", r#"{"comfyui_server_id":3}"#);
        assert_eq!(resolved.target_type, "comfyui");
        assert_eq!(resolved.upstream_path, "/prompt");
        assert_eq!(resolved.comfyui_server_id, Some(3));
        assert_eq!(resolved.comfyui_server_ids, vec![3]);
        assert_eq!(resolved.comfyui_workflow_id, Some(9));
        assert!(!resolved.is_cascade);
    }

    #[test]
    fn legacy_workflow_binding_still_overrides() {
        let mut resolved = ResolvedForward {
            comfyui_workflow_id: Some(9),
            ..Default::default()
        };
        apply_comfyui_channel_config(
            &mut resolved,
            "comfyui",
            r#"{"comfyui_workflow_id":5}"#,
        );
        assert_eq!(resolved.comfyui_workflow_id, Some(5));
        assert_eq!(resolved.comfyui_server_id, None);
    }

    #[test]
    fn other_provider_untouched() {
        let mut resolved = ResolvedForward::default();
        apply_comfyui_channel_config(&mut resolved, "custom", r#"{"comfyui_server_id":1}"#);
        assert_eq!(resolved.target_type, "openai");
        assert_eq!(resolved.comfyui_server_id, None);
        assert!(resolved.comfyui_server_ids.is_empty());
    }

    #[test]
    fn multi_ids_and_dispatch() {
        let mut resolved = ResolvedForward::default();
        apply_comfyui_channel_config(
            &mut resolved,
            "comfyui",
            r#"{"comfyui_server_ids":[4,2,4],"comfyui_dispatch":"least_busy"}"#,
        );
        assert_eq!(resolved.comfyui_server_ids, vec![4, 2]);
        assert_eq!(resolved.comfyui_server_id, Some(4));
        assert_eq!(resolved.comfyui_dispatch.as_deref(), Some("least_busy"));
    }
}

// ── URL 构建 ──────────────────────────────────────────────────

/// 构建上游完整 URL，支持 ${model} 变量替换。
/// 可灵模型会根据已转换的请求体动态调整路径。
pub fn build_upstream_url(
    base_url: &str,
    resolved: &ResolvedForward,
    model: &str,
    api_key: &str,
) -> String {
    // 即梦AI：端点固定拼接 域名+Action+Version
    if resolved.target_type.starts_with("jimeng_") {
        return format!(
            "{}/?Action=CVSync2AsyncSubmitTask&Version=2022-08-31",
            base_url.trim_end_matches('/')
        );
    }

    let path = resolved.upstream_path.replace("${model}", model);

    if resolved.auth_type == "query_key" {
        // Gemini 风格: URL 中带 key 参数
        format!("{}?key={}", join_url(base_url, &path), api_key)
    } else {
        join_url(base_url, &path)
    }
}

/// 可灵动态路径解析：根据已转换的上游请求体内容动态调整端点路径。
/// - `kling`：旧 /v1/videos/* 文图多图分发；Omni 固定
/// - `kling_video`：有 `contents` → `/image-to-video/${model}`，否则 `/text-to-video/${model}`；Omni 固定
pub fn resolve_kling_dynamic_path(
    resolved: &mut ResolvedForward,
    upstream_body: &serde_json::Value,
) {
    let tt = resolved.target_type.as_str();
    if tt != "kling" && tt != "kling_video" {
        return;
    }
    let path = resolved.upstream_path.as_str();

    // Omni 端点由转发规则直接指定，不做动态调整
    if path.contains("omni-video") || path.contains("omni-image") {
        return;
    }

    // 新协议：文/图共用一条规则，有非空 contents → image-to-video，否则 text-to-video
    if tt == "kling_video"
        && (path.contains("/text-to-video/") || path.contains("/image-to-video/"))
    {
        let suffix = path.rsplit('/').next().unwrap_or("");
        if suffix.is_empty() {
            return;
        }
        let has_contents = upstream_body
            .get("contents")
            .and_then(|v| v.as_array())
            .is_some_and(|a| !a.is_empty());
        let prefix = if has_contents {
            "image-to-video"
        } else {
            "text-to-video"
        };
        resolved.upstream_path = format!("/{}/{}", prefix, suffix);
        return;
    }

    // 旧协议视频动态路由
    if path.contains("text2video")
        || path.contains("image2video")
        || path.contains("multi-image2video")
    {
        if upstream_body
            .get("image_list")
            .and_then(|v| v.as_array())
            .map_or(false, |a| !a.is_empty())
        {
            resolved.upstream_path = "/v1/videos/multi-image2video".to_string();
        } else if upstream_body.get("image").is_some() || upstream_body.get("image_tail").is_some()
        {
            resolved.upstream_path = "/v1/videos/image2video".to_string();
        } else {
            resolved.upstream_path = "/v1/videos/text2video".to_string();
        }
        return;
    }

    // 旧协议图片动态路由
    if path.contains("images") {
        if upstream_body
            .get("subject_image_list")
            .and_then(|v| v.as_array())
            .map_or(false, |a| !a.is_empty())
        {
            resolved.upstream_path = "/v1/images/multi-image2image".to_string();
        }
    }
}

/// 辅助函数：解析图片数据，支持 Data URI 和纯 Base64，提取对应的二进制字节和 MIME 类型。
/// 优化点：零堆内存分配，使用 Rust 切片模式匹配（Slice Pattern Matching）实现超高性能魔数判定。
fn parse_image_data(trimmed_url: &str) -> Option<(Vec<u8>, &str)> {
    use base64::Engine;
    let trimmed_url = trimmed_url.trim();
    if trimmed_url.is_empty() {
        return None;
    }

    // 统一的 Base64 解码闭包，支持带填充与无填充
    let decode_b64 = |s: &str| {
        base64::engine::general_purpose::STANDARD
            .decode(s)
            .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(s))
    };

    // 1. Data URI：必须含 ;base64,（与历史 GPT edits 一致）
    if let Some(rest) = trimmed_url.strip_prefix("data:") {
        let (meta, payload) = rest.split_once(";base64,")?;
        if let Ok(bytes) = decode_b64(payload) {
            return Some((bytes, meta));
        }
        return None;
    }

    // 2. 排除 URL/路径类型（Base64 字符集不含 '.' 或 ':'），随后尝试纯 Base64 解码
    if !trimmed_url.contains('.') && !trimmed_url.contains(':') {
        if let Ok(bytes) = decode_b64(trimmed_url) {
            if bytes.len() > 10 {
                // 利用 Rust 声明式切片模式匹配判定图片格式，编译器将生成极佳的汇编跳转
                let mime = match bytes.as_slice() {
                    [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, ..] => "image/png",
                    [0xFF, 0xD8, 0xFF, ..] => "image/jpeg",
                    [0x47, 0x49, 0x46, 0x38, ..] => "image/gif",
                    [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => {
                        "image/webp"
                    }
                    _ => "image/png",
                };
                return Some((bytes, mime));
            }
        }
    }

    None
}

/// 将已转换的图片 JSON body 构建为 reqwest::multipart::Form。
/// - images 数组中的每个元素 → 根据图片数量映射为 image 或 image[] part（支持 data URI/纯 base64/并发异步下载 URL 转换为二进制，若失败则回退直传）
/// - mask 字段 → mask part（支持 data URI/纯 base64/并发异步下载 URL 转换为二进制，若失败则回退直传）
/// - 其他字段 → text part（model、prompt、size 等）
///
/// 参考文档：https://developers.openai.com/api/reference/resources/images/methods/edit
pub async fn build_edits_multipart(
    client: Option<&reqwest::Client>,
    upstream_body: &serde_json::Value,
) -> reqwest::multipart::Form {
    let mut form = reqwest::multipart::Form::new();
    let obj = match upstream_body.as_object() {
        Some(o) => o,
        None => return form,
    };

    // 辅助闭包：快速提取某个 JSON 节点中的所有图片 URL/Base64（兼容单字符串、对象数组等多种格式，避免两处提取逻辑的重复书写）
    let get_urls =
        |v: &serde_json::Value| collect_image_urls(&serde_json::json!({ "t": v }), &["t"]);

    // 1. 函数式迭代提取所有图片及 mask URL 列表
    let all_urls: Vec<String> = obj
        .iter()
        .filter_map(|(k, v)| {
            if matches!(k.as_str(), "images" | "image" | "image_urls" | "image[]") {
                Some(get_urls(v))
            } else if k == "mask" {
                v.as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| vec![s.to_string()])
            } else {
                None
            }
        })
        .flatten()
        .collect();

    // 2. 并发下载并建立缓存映射
    let resolved = resolve_image_urls(client, &all_urls).await;
    use std::collections::HashMap;
    let url_to_data: HashMap<_, _> = all_urls
        .into_iter()
        .zip(resolved)
        .filter_map(|(url, opt)| opt.map(|d| (url.trim().to_string(), d)))
        .collect();

    // 3. 辅助闭包：构建二进制文件 Part（使用组合子扁平化解析逻辑）
    let add_file_part = |form_ref: reqwest::multipart::Form,
                         part_name: &str,
                         image_url: &str,
                         default_filename: &str|
     -> reqwest::multipart::Form {
        let trimmed = image_url.trim();
        if trimmed.is_empty() {
            return form_ref;
        }

        use base64::Engine;
        let resolved_bytes = url_to_data
            .get(trimmed)
            .and_then(|resolved_val| {
                let mime = resolved_val.get("mime_type")?.as_str()?;
                let b64 = resolved_val.get("data")?.as_str()?;
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(b64)
                    .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(b64))
                    .ok()?;
                Some((bytes, mime.to_string()))
            })
            .or_else(|| parse_image_data(trimmed).map(|(b, m)| (b, m.to_string())));

        if let Some((bytes, mime)) = resolved_bytes {
            let ext = mime
                .split('/')
                .last()
                .unwrap_or("png")
                .split(';')
                .next()
                .unwrap_or("png")
                .trim();
            let filename = format!("{}.{}", default_filename, ext);

            // 打印二进制文件 Part 属性信息
            tracing::info!(
                "[Multipart File Part] 键: {}, 文件名: {}, MIME: {}, 大小: {} 字节",
                part_name,
                filename,
                mime,
                bytes.len()
            );

            let part = reqwest::multipart::Part::bytes(bytes)
                .file_name(filename)
                .mime_str(&mime)
                .unwrap_or_else(|_| reqwest::multipart::Part::bytes(Vec::new()));
            form_ref.part(part_name.to_string(), part)
        } else {
            // 打印文本类型的图片/链接 Part 信息
            tracing::info!(
                "[Multipart Text File Part] 键: {}, 值(URL): {}",
                part_name,
                trimmed
            );
            form_ref.text(part_name.to_string(), trimmed.to_string())
        }
    };

    // 4. 遍历组装表单项
    for (key, value) in obj {
        if matches!(key.as_str(), "images" | "image" | "image_urls" | "image[]") {
            // 兼容多种图片键名，提取对应的图片 URL 或 Base64 列表
            let urls = get_urls(value);
            // 单图使用 "image" 以保持对 dall-e-2 及单图场景的广泛兼容，多图使用 "image[]" 以契合多图模型规范
            let part_name = if urls.len() == 1 { "image" } else { "image[]" };
            for url in urls {
                form = add_file_part(form, part_name, &url, "image");
            }
        } else if key == "mask" {
            // mask 字段特殊处理，支持 base64 解码为二进制文件 Part，以便契合图片编辑的 mask 格式要求
            let mask_val = value.as_str().unwrap_or("");
            form = add_file_part(form, "mask", mask_val, "mask");
        } else {
            // 其他字段：序列化为文本 Part（支持字符串/数值/布尔等）
            let text_val = match value {
                serde_json::Value::String(s) => s.clone(),
                serde_json::Value::Null => continue,
                other => other.to_string(),
            };

            // 打印普通文本 Part
            tracing::info!("[Multipart Text Part] 键: {}, 值: {}", key, text_val);

            form = form.text(key.clone(), text_val);
        }
    }

    form
}

// ── 请求体转换 ─────────────────────────────────────────────────

/// 将 OpenAI 格式请求体转换为目标上游格式。
///
/// 数据驱动映射：
/// - dashscope（视频）: prompt → input.prompt + parameters 格式
/// - volcengine（图片/视频）: prompt → content[{type:"text",text:...}]
/// - volcengine_chat / volcengine（聊天）: 保持 OpenAI 格式（火山兼容）
/// - gemini / gemini_image: messages/prompt → contents[{parts:[{text:...}]}]
/// - anthropic: messages → Anthropic Messages 格式
/// - openai / 其他: 直接透传
pub async fn transform_request_body(
    resolved: &ResolvedForward,
    model: &str,
    body: &serde_json::Value,
    category: &str,
    // billing_rule: 模型关联的计费规则实体上下文，
    // 通过判断 billing_type 是否为 "tokens" 决定是否跳过视频/图片的 resolution/duration 注入；
    // 通过判断 billing_rule 是否为 "image_resolution" 决定图片是否启用分辨率自适应提取与兜底
    billing_rule: Option<&crate::models::BillingRule>,
    // http_client: 图片模型用于下载 HTTP 图片 URL 转 base64
    http_client: Option<&reqwest::Client>,
) -> serde_json::Value {
    let mut result = match resolved.target_type.as_str() {
        // 火山引擎 AI MediaKit 画质增强与字幕擦除：重构并生成符合火山官方 API 规范的请求体
        "volcengine_media_enhance" => {
            #[cfg(feature = "plugin_volcengine_enhance")]
            {
                let match_key = resolved.mid.as_deref().unwrap_or("");
                build_volcengine_media_enhance_body(match_key, body)
            }
            #[cfg(not(feature = "plugin_volcengine_enhance"))]
            {
                body.clone()
            }
        }

        // Bytefor 视频生成：将 OpenAI 兼容格式转换为 Bytefor 视频生成 API 格式
        "bytefor_video" => build_bytefor_video_body(model, body),

        // ATP Token 视频生成：将 OpenAI / 阿里百炼 格式请求转换为 ATP Token omni media tasks 格式
        // 参考文档：https://atptoken.ai/zh-cn/docs/media-video
        "atp_video" => build_atp_video_body(model, body),

        // 可灵 AI 视频/图片：旧 /v1/videos/* 扁平协议
        "kling" => build_kling_body(model, body, category, &resolved.upstream_path),
        // 可灵 3.0 推荐：URL 含模型，body 为 contents/settings/options
        "kling_video" => build_kling_v3_body(body, &resolved.upstream_path),

        // 阿里百炼 DashScope 视频：OpenAI → input/parameters 格式
        // 参考文档：https://help.aliyun.com/zh/model-studio/text-to-video-api-reference
        "dashscope" => build_dashscope_video_body(model, body),

        // 火山方舟图片（/api/v3/images/generations）: 保持 OpenAI 兼容格式
        // 参考 Seedream 5.0 API: https://www.volcengine.com/docs/82379/1541523
        "volcengine_image" => {
            let mut fwd = body.clone();
            fwd["model"] = serde_json::json!(model);

            // 优化与精简：当 size 不存在时取 resolution 参数，若两者均不存在则兜底为 "2k" 并赋值给 size；处理完毕后删除 resolution 字段，防止冗余或非法参数传到火山上游
            if fwd.get("size").is_none() {
                let size_val = fwd
                    .get("resolution")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("2k")
                    .to_string();
                fwd["size"] = serde_json::json!(size_val);
            }
            if let Some(obj) = fwd.as_object_mut() {
                obj.remove("resolution");
            }

            // 火山方舟 image 原生支持字符串和数组，用 collect_image_urls 统一收集
            let img_urls = collect_image_urls(body, &["image", "image_urls"]);
            if let Some(obj) = fwd.as_object_mut() {
                obj.remove("image");
                obj.remove("image_urls");
                match img_urls.len() {
                    0 => {}
                    1 => {
                        obj.insert("image".to_string(), serde_json::json!(&img_urls[0]));
                    }
                    _ => {
                        obj.insert("image".to_string(), serde_json::json!(img_urls));
                    }
                }
            }

            // n > 1 → 启用组图: sequential_image_generation = "auto"
            let n = body.get("n").and_then(|v| v.as_i64()).unwrap_or(1);
            if n > 1 {
                fwd["sequential_image_generation"] = serde_json::json!("auto");
                fwd["sequential_image_generation_options"] = serde_json::json!({
                    "max_images": n
                });
            }
            // n 已转换为官方参数，删除避免冗余传到上游
            if let Some(obj) = fwd.as_object_mut() {
                obj.remove("n");
            }
            // watermark 直接透传（火山方舟原生支持，默认 true）
            fwd
        }

        // 阿里百炼图像生成: prompt → input.prompt
        "dashscope_image" => build_dashscope_image_body(model, body),

        // 火山方舟视频（/api/v3/contents/generations/tasks）: prompt → content 格式
        // 参考火山引擎 Seedance 2.0 官方 API：https://www.volcengine.com/docs/82379/1520757
        "volcengine" => {
            let mut fwd = build_volcengine_content_body(model, body);
            // 样片模式（draft:true）上游强制锁 480p，用户传入的分辨率不会生效；
            // 这里把发往上游的体也归一为 480p，使实际请求与方舟行为一致。
            if body.get("draft").and_then(|v| v.as_bool()) == Some(true) {
                fwd["resolution"] = serde_json::json!("480p");
            } else if let Some(res) = fwd.get("resolution").and_then(|v| v.as_str()) {
                // resolution 归一化为小写（火山 API 接受 720p/1080p/480p 等小写格式）
                fwd["resolution"] = serde_json::json!(res.to_lowercase());
            } else {
                fwd["resolution"] = serde_json::json!("720p");
            }
            fwd
        }

        // MiniMax 视频生成（/v2/video_generation）
        "minimax_video" => build_minimax_video_body(model, body),

        // MiniMax 图片生成（/v1/image_generation）：文生图 + 图生图
        // 参考：https://platform.minimaxi.com/docs/api-reference/image-generation-t2i
        //       https://platform.minimaxi.com/docs/api-reference/image-generation-i2i
        "minimax_image" => build_minimax_image_body(model, body),

        // 火山方舟聊天：保持 OpenAI 格式（火山完全兼容 OpenAI）
        "volcengine_chat" => {
            let mut fwd = body.clone();
            fwd["model"] = serde_json::json!(model);
            fwd
        }

        // Gemini 图片：prompt → contents 格式，支持图生图/多图生图
        // 参考 Google Gemini API: generationConfig.candidateCount / imageConfig
        // 图片 inline_data 格式: https://ai.google.dev/api/caching?hl=zh-cn#Blob
        "gemini_image" => {
            let prompt = body["prompt"].as_str().unwrap_or("Generate an image");

            let mut gen_config = serde_json::json!({
                "responseModalities": ["IMAGE"]
            });

            // n → candidateCount（生成数量）
            if let Some(n) = body.get("n").and_then(|v| v.as_i64()) {
                if n > 1 {
                    gen_config["candidateCount"] = serde_json::json!(n);
                }
            }

            // imageConfig 构建
            let mut img_cfg = serde_json::Map::new();
            let size_str = body.get("size").and_then(|v| v.as_str()).unwrap_or("");
            let size_is_ratio = size_str.contains(':');

            // 比例优先级：ratio > size(含':')
            let aspect_ratio = body.get("ratio").and_then(|v| v.as_str()).or_else(|| {
                if size_is_ratio {
                    Some(size_str)
                } else {
                    None
                }
            });
            if let Some(r) = aspect_ratio {
                img_cfg.insert("aspectRatio".to_string(), serde_json::json!(r));
            }

            // 分辨率优先级：resolution > size(不含':') > 兜底 "1k"
            let image_size = body
                .get("resolution")
                .and_then(|v| v.as_str())
                .or_else(|| {
                    if !size_is_ratio && !size_str.is_empty() {
                        Some(size_str)
                    } else {
                        None
                    }
                })
                .unwrap_or("1k");
            img_cfg.insert("imageSize".to_string(), serde_json::json!(image_size));

            gen_config["imageConfig"] = serde_json::Value::Object(img_cfg);

            // ── 图生图/多图生图：收集参考图转为 Gemini inline_data 格式 ──
            // resolve_image_urls 统一处理 data URI / 纯 base64 / HTTP URL，失败项跳过
            let all_urls = collect_image_urls(body, &["image", "image_urls"]);
            let resolved = resolve_image_urls(http_client, &all_urls).await;
            let mut image_parts: Vec<serde_json::Value> = resolved
                .into_iter()
                .flatten()
                .map(|v| serde_json::json!({"inline_data": v}))
                .collect();

            // 构建 contents：文本 prompt + 图片 inline_data（如有）
            let mut parts: Vec<serde_json::Value> = Vec::new();
            parts.push(serde_json::json!({"text": prompt}));
            parts.append(&mut image_parts);

            let mut result = serde_json::json!({
                "contents": [{"parts": parts, "role": "user"}],
                "generationConfig": gen_config
            });

            // Google Search 搜索增强工具
            let gs = body
                .get("google_search")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let gis = body
                .get("google_image_search")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if gs || gis {
                result["tools"] = serde_json::json!([{"google_search": {}}]);
            }

            result
        }

        // Gemini 聊天：messages → contents 格式
        "gemini" => {
            let mut contents = Vec::new();
            let mut system_instruction: Option<serde_json::Value> = None;

            if let Some(messages) = body.get("messages").and_then(|m| m.as_array()) {
                for msg in messages {
                    let role = msg["role"].as_str().unwrap_or("user");
                    let text = match &msg["content"] {
                        serde_json::Value::String(s) => s.clone(),
                        v if !v.is_null() => v.to_string(),
                        _ => continue,
                    };
                    if role == "system" {
                        system_instruction = Some(serde_json::json!({
                            "parts": [{"text": text}]
                        }));
                    } else {
                        let gemini_role = if role == "assistant" { "model" } else { "user" };
                        contents.push(serde_json::json!({
                            "role": gemini_role,
                            "parts": [{"text": text}]
                        }));
                    }
                }
            }

            let mut result = serde_json::json!({"contents": contents});
            if let Some(si) = system_instruction {
                result["systemInstruction"] = si;
            }
            // 透传 generationConfig 和 stream_options（允许对象或null值）
            if let Some(gc) = body.get("generationConfig") {
                result["generationConfig"] = gc.clone();
            } else {
                let mut gen_config = serde_json::Map::new();
                if let Some(t) = body.get("temperature") {
                    gen_config.insert("temperature".to_string(), t.clone());
                }
                if let Some(t) = body.get("top_p") {
                    gen_config.insert("topP".to_string(), t.clone());
                }
                if let Some(t) = body.get("max_tokens") {
                    gen_config.insert("maxOutputTokens".to_string(), t.clone());
                }
                if !gen_config.is_empty() {
                    result["generationConfig"] = serde_json::Value::Object(gen_config);
                }
            }

            if let Some(opts) = body.get("stream_options") {
                result["stream_options"] = opts.clone();
            }

            result
        }

        // Anthropic 聊天：OpenAI messages → Anthropic 格式
        // system 优先级：请求体顶层 system 参数 > messages 中 role=system 的内容
        "anthropic" => {
            let mut messages = Vec::new();
            let mut system_from_messages: Option<serde_json::Value> = None;

            if let Some(msgs) = body.get("messages").and_then(|m| m.as_array()) {
                for msg in msgs {
                    let role = msg["role"].as_str().unwrap_or("user");
                    if role == "system" {
                        // 仅在顶层 system 未提供时，才从 messages 中提取
                        if body.get("system").is_none() {
                            let content = &msg["content"];
                            system_from_messages = match content {
                                serde_json::Value::String(s) => Some(serde_json::json!(s)),
                                v if !v.is_null() => Some(v.clone()),
                                _ => None,
                            };
                        }
                    } else {
                        // user/assistant 消息：保留原始 content 结构（字符串或多模态数组）
                        messages.push(
                            serde_json::json!({"role": role, "content": msg["content"].clone()}),
                        );
                    }
                }
            }

            let mut result = serde_json::json!({
                "model": model,
                "messages": messages,
                "max_tokens": body.get("max_tokens").and_then(|v| v.as_i64()).unwrap_or(4096),
            });

            // system 参数：顶层优先（支持字符串和数组格式），其次 messages 中提取
            if let Some(sys) = body.get("system") {
                result["system"] = sys.clone();
            } else if let Some(sys) = system_from_messages {
                result["system"] = sys;
            }

            // 透传 Anthropic 原生参数
            for key in &[
                "temperature",
                "top_p",
                "top_k",
                "stream",
                "stop_sequences",
                "metadata",
                "tools",
                "tool_choice",
                "thinking",
                "reasoning_effort",
            ] {
                if let Some(v) = body.get(*key) {
                    result[*key] = v.clone();
                }
            }
            result
        }

        // 腾讯云 VOD AIGC：独立构建请求体，参数严格映射为腾讯云 PascalCase
        "tencent_vod_image" => build_tencent_vod_image_body(model, body),
        "tencent_vod_video" => build_tencent_vod_video_body(model, body),

        // 即梦AI（火山引擎 CV 视觉服务）：OpenAI → 即梦格式
        "jimeng_image" => build_jimeng_image_body(model, body),
        "jimeng_video" => build_jimeng_video_body(model, body),

        // GPT 官方图片：image/image_urls → GPT 官方 images 数组
        // 参考文档：https://developers.openai.com/api/reference/resources/images/methods/edit
        // edits 端点要求 images 数组，元素格式: { image_url: "data:...;base64,..." } 或 { image_url: "https://..." }
        "gpt" if category == "图片" => {
            let mut fwd = body.clone();
            fwd["model"] = serde_json::json!(model);
            // 提取各种图片参数中的图片地址（自动去重），不下载转 base64，直接统一构建为 images 数组直传
            let all_urls = collect_image_urls(body, &["image", "image_urls", "images", "image[]"]);
            let entries: Vec<serde_json::Value> = all_urls
                .iter()
                .filter(|url| !url.is_empty())
                .map(|url| serde_json::json!({ "image_url": url }))
                .collect();
            if let Some(obj) = fwd.as_object_mut() {
                obj.remove("image");
                obj.remove("images");
                obj.remove("image_urls");
                obj.remove("image[]");
                if !entries.is_empty() {
                    obj.insert("images".to_string(), serde_json::json!(entries));
                }
            }
            fwd
        }

        // 火山方舟语音合成 TTS V3 SSE：OpenAI /v1/audio/speech → 火山 V3 SSE 格式
        // 官方请求体: { user, req_params: { text, speaker, audio_params: { format, sample_rate }, mix_speaker? } }
        // 参考文档：https://www.volcengine.com/docs/6561/1598757
        "volcengine_tts" => {
            // 官方格式优先：如果已包含 req_params，直接使用（透传原生参数）
            if body.get("req_params").is_some() {
                let mut fwd = body.clone();
                // 确保 user.uid 存在
                if fwd.get("user").is_none() {
                    fwd["user"] = serde_json::json!({ "uid": "tokensbyte" });
                }
                return fwd;
            }

            // OpenAI 格式转换：input/voice/response_format/speed → req_params
            let text = body.get("input").and_then(|v| v.as_str()).unwrap_or("");
            let speaker = body.get("voice").and_then(|v| v.as_str()).unwrap_or("");
            let format = body
                .get("response_format")
                .and_then(|v| v.as_str())
                .unwrap_or("mp3");
            let sample_rate = body
                .get("sample_rate")
                .and_then(|v| v.as_i64())
                .unwrap_or(24000);
            let speed = body
                .get("speed")
                .filter(|v| v.is_number())
                .cloned()
                .unwrap_or_else(|| serde_json::json!(0));

            let mut req_params = serde_json::json!({
                "text": text,
                "speaker": speaker,
                "audio_params": {
                    "format": format,
                    "sample_rate": sample_rate,
                    "speech_rate": speed
                }
            });
            // 透传混音配置（mix_speaker）
            if let Some(mix) = body.get("mix_speaker") {
                req_params["mix_speaker"] = mix.clone();
            }

            serde_json::json!({
                "user": { "uid": "tokensbyte" },
                "req_params": req_params
            })
        }

        // 火山 Seed-TTS 3.0 新接口：OpenAI /v1/audio/speech → /api/v3/text-to-speech/${voice}/streaming
        // 官方请求体: { text, model_id, output_format: {format, sample_rate, bit_rate}, enable_subtitle?, ... }
        // 音色在 URL 路径里（由 relay::audio 替换 ${voice}），不进 body；
        // 以克隆 + 剔除 OpenAI 专有字段的方式透传其余新接口参数
        "volcengine_tts_v3" => {
            let mut fwd = body.clone();
            let text = body
                .get("input")
                .and_then(|v| v.as_str())
                .or_else(|| body.get("text").and_then(|v| v.as_str()))
                .unwrap_or("");
            fwd["text"] = serde_json::json!(text);
            fwd["model_id"] = serde_json::json!(model);
            if fwd.get("output_format").is_none() {
                fwd["output_format"] = serde_json::json!({
                    "format": body
                        .get("response_format")
                        .and_then(|v| v.as_str())
                        .unwrap_or("mp3"),
                    "sample_rate": body
                        .get("sample_rate")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(24000),
                    "bit_rate": body
                        .get("bit_rate")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(64000)
                });
            }
            if let Some(obj) = fwd.as_object_mut() {
                for key in [
                    "input",
                    "voice",
                    "model",
                    "response_format",
                    "speed",
                    "sample_rate",
                    "bit_rate",
                ] {
                    obj.remove(key);
                }
            }
            fwd
        }

        _ => {
            let mut fwd = body.clone();
            fwd["model"] = serde_json::json!(model);
            fwd
        }
    };

    // 视频模型默认参数兜底（确保上游数据与计费一致）
    // 跳过条件：仅对标准的 OpenAI 兼容渠道注入，其他已定制渠道在各自构建函数中管理，无需在此注入以防报错
    let is_token_billing = billing_rule.as_ref().map(|r| r.billing_type.as_str()) == Some("tokens");
    if category == "视频"
        && !is_token_billing
        && matches!(resolved.target_type.as_str(), "openai" | "apimart")
    {
        if result.get("resolution").is_none() {
            result["resolution"] = serde_json::json!("720p");
        }
        if result.get("duration").is_none() {
            result["duration"] = serde_json::json!(5);
        }
    }

    // APIMart 渠道特判：当入参包含 size 且为 k 结尾，且包含 ratio 时，将 ratio 的值赋给 size 并删除 ratio
    if resolved.target_type == "apimart" {
        if let Some(size_val) = result.get("size").and_then(|v| v.as_str()) {
            let size_lower = size_val.trim().to_lowercase();
            if size_lower.ends_with('k') && result.get("ratio").is_some() {
                if let Some(ratio_val) = result.get("ratio").cloned() {
                    result["size"] = ratio_val;
                    if let Some(obj) = result.as_object_mut() {
                        obj.remove("ratio");
                    }
                }
            }
        }
    }

    // 统一后处理：web_search 联网搜索参数转换
    convert_web_search(&mut result, body, &resolved.target_type);

    // 统一后处理：对所有聊天模型的流式请求，设置 stream_options.include_usage = true
    // 确保流式聊天时能获取到 token 使用量进行计费
    if category == "聊天" {
        // 检查是否是流式请求
        let is_stream = body
            .get("stream")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        if is_stream {
            // 明确白名单：对所有使用 OpenAI 格式的模型应用此设置
            // 注意：即使转发规则没有设置 target_type，第 151 行会默认设置为 "openai"
            let is_openai_format =
                matches!(resolved.target_type.as_str(), "openai" | "volcengine_chat");

            if is_openai_format {
                if let Some(obj) = result.as_object_mut() {
                    if let Some(options) = obj
                        .get_mut("stream_options")
                        .and_then(|v| v.as_object_mut())
                    {
                        // 如果已有 stream_options，确保 include_usage = true
                        options.insert("include_usage".to_string(), serde_json::json!(true));
                    } else {
                        // 否则，添加 stream_options
                        obj.insert(
                            "stream_options".to_string(),
                            serde_json::json!({ "include_usage": true }),
                        );
                    }
                }
            }
        }
    }

    if resolved.content_to_prompt {
        apply_content_to_prompt(&mut result);
    }

    // 声明式请求体转换（转发规则 config_json.body_transform）：所有内置构建/后处理完成后的最后一道精修，
    // 字段重命名/嵌套搬运/模板拼接/类型转换等均在此按序执行，无需为每个上游硬编码
    if !resolved.body_transform.is_empty() {
        apply_body_transform(&resolved.body_transform, &mut result);
    }

    result
}

// ── 声明式请求体转换（body_transform）─────────────────────

/// 按点路径（如 "metadata.content"）读取值；任一层级缺失返回 None
fn bt_get<'a>(root: &'a serde_json::Value, path: &str) -> Option<&'a serde_json::Value> {
    let mut cur = root;
    for seg in path.split('.').filter(|s| !s.is_empty()) {
        cur = cur.get(seg)?;
    }
    Some(cur)
}

/// 按点路径取出并删除值；路径不存在返回 None
fn bt_take(root: &mut serde_json::Value, path: &str) -> Option<serde_json::Value> {
    let segs: Vec<&str> = path.split('.').filter(|s| !s.is_empty()).collect();
    if segs.is_empty() {
        return None;
    }
    let mut cur = root;
    for seg in &segs[..segs.len() - 1] {
        cur = cur.get_mut(seg)?;
    }
    cur.as_object_mut()?.remove(segs[segs.len() - 1])
}

/// 按点路径写入值，中间层级自动创建（非对象层级会被重建为空对象）；
/// merge=true 且目标为已存在对象时合并同级字段，否则覆盖。非对象根直接返回，不修改原值。
fn bt_set(root: &mut serde_json::Value, path: &str, value: serde_json::Value, merge: bool) {
    let segs: Vec<&str> = path.split('.').filter(|s| !s.is_empty()).collect();
    if segs.is_empty() {
        return;
    }
    let mut cur = root;
    for seg in &segs[..segs.len() - 1] {
        let Some(obj) = cur.as_object_mut() else {
            return;
        };
        let entry = obj
            .entry((*seg).to_string())
            .or_insert_with(|| serde_json::json!({}));
        if !entry.is_object() {
            *entry = serde_json::json!({});
        }
        cur = entry;
    }
    let Some(obj) = cur.as_object_mut() else {
        return;
    };
    let key = segs[segs.len() - 1].to_string();
    if merge {
        if let serde_json::Value::Object(new_map) = value {
            if let Some(map) = obj.get_mut(&key).and_then(|v| v.as_object_mut()) {
                for (k, v) in new_map {
                    map.insert(k, v);
                }
                return;
            }
            // 目标不存在时退化为直接写入原对象（如 content → metadata.content 新建嵌套）
            obj.insert(key, serde_json::Value::Object(new_map));
            return;
        }
        // 源值非对象（数组/标量）：合并语义不适用，直接写入，避免 move 嵌套路径时静默丢值（如 ratio → metadata.ratio）
    }
    obj.insert(key, value);
}

/// JSON 值 → 模板占位符字符串：字符串原样取，数字/布尔用 to_string，
/// 对象/数组用紧凑 JSON，null 为空串；仅用于 template 拼接展示，不用于其他类型转换（避免数字失真）
fn bt_value_to_string(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::Null => String::new(),
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::Bool(b) => b.to_string(),
        other => other.to_string(),
    }
}

/// 按序执行 body_transform 声明式转换指令（各操作语义见 BodyTransformOp 文档）。
/// 任意指令缺少必要字段时静默跳过该条，不阻断后续指令；请求体非 JSON 对象时直接返回。
pub fn apply_body_transform(ops: &[BodyTransformOp], root: &mut serde_json::Value) {
    if !root.is_object() {
        return;
    }
    for op in ops {
        match op.op.as_str() {
            // rename/move：源字段取出后写入目标路径；move 目标已存在对象时合并，同名键会被源值覆盖；rename 直接覆盖
            "rename" | "move" => {
                let (Some(from), Some(to)) = (op.from.as_deref(), op.to.as_deref()) else {
                    continue;
                };
                if from == to {
                    continue;
                }
                if let Some(v) = bt_take(root, from) {
                    bt_set(root, to, v, op.op == "move");
                }
            }
            // template：${字段} 占位符拼接写入目标；目标已有非 null 值时不覆盖也不删源；
            // 所有引用均为空/缺失时不写入，避免产出空值参数导致上游报错；源字段删除可用 remove_sources: false 关闭
            "template" => {
                let (Some(to), Some(tpl)) = (op.to.as_deref(), op.template.as_deref()) else {
                    continue;
                };
                if bt_get(root, to).map(|v| !v.is_null()).unwrap_or(false) {
                    continue;
                }
                let mut out = String::new();
                let mut refs: Vec<String> = Vec::new();
                let mut any_value = false;
                let mut rest = tpl;
                while let Some(start) = rest.find("${") {
                    out.push_str(&rest[..start]);
                    let after = &rest[start + 2..];
                    match after.find('}') {
                        Some(end) => {
                            let name = &after[..end];
                            if let Some(v) = bt_get(root, name) {
                                if !v.is_null() {
                                    any_value = true;
                                }
                                out.push_str(&bt_value_to_string(v));
                            }
                            refs.push(name.to_string());
                            rest = &after[end + 1..];
                        }
                        None => {
                            // 未闭合的占位符按字面量原样保留，不终止处理（防止一个格式错误的指令丢弃整个模板）
                            out.push_str("${");
                            rest = after;
                        }
                    }
                }
                out.push_str(rest);
                if !any_value {
                    continue;
                }
                bt_set(root, to, serde_json::json!(out), false);
                if op.remove_sources.unwrap_or(true) {
                    for name in refs {
                        bt_take(root, &name);
                    }
                }
            }
            // cast：类型转换，失败时保留原值（先 take 再 set，转换失败时原值写回不丢失）
            "cast" => {
                let Some(field) = op.field.as_deref().or(op.from.as_deref()) else {
                    continue;
                };
                let Some(to_type) = op.to_type.as_deref() else {
                    continue;
                };
                let Some(v) = bt_take(root, field) else {
                    continue;
                };
                let casted = match to_type {
                    "string" => serde_json::json!(bt_value_to_string(&v)),
                    "int" | "number" => {
                        if v.is_number() {
                            v
                        } else if let Some(s) = v.as_str() {
                            let s = s.trim();
                            if let Ok(i) = s.parse::<i64>() {
                                serde_json::json!(i)
                            } else if let Ok(f) = s.parse::<f64>() {
                                serde_json::json!(f)
                            } else {
                                v
                            }
                        } else if let Some(b) = v.as_bool() {
                            serde_json::json!(if b { 1 } else { 0 })
                        } else {
                            v
                        }
                    }
                    "bool" => match &v {
                        serde_json::Value::Bool(_) => v,
                        serde_json::Value::String(s) => serde_json::json!(matches!(
                            s.trim().to_lowercase().as_str(),
                            "true" | "1" | "yes"
                        )),
                        serde_json::Value::Number(n) => {
                            serde_json::json!(n.as_f64().map(|f| f != 0.0).unwrap_or(false))
                        }
                        _ => v,
                    },
                    _ => v,
                };
                bt_set(root, field, casted, false);
            }
            // set：无条件写入；default：仅当字段不存在或为 null 时写入（给上游补默认参数）
            "set" | "default" => {
                let Some(field) = op.field.as_deref().or(op.from.as_deref()) else {
                    continue;
                };
                let Some(value) = op.value.clone() else {
                    continue;
                };
                if op.op == "default"
                    && bt_get(root, field).map(|v| !v.is_null()).unwrap_or(false)
                {
                    continue;
                }
                bt_set(root, field, value, false);
            }
            // delete：删除字段（支持嵌套路径）；不存在时静默跳过；field 缺省回退 from，兼容 {"op":"delete","from":"x"} 写法；同时兼容 delete 误配 to 字段（忽略）
            "delete" => {
                let Some(field) = op.field.as_deref().or(op.from.as_deref()) else {
                    continue;
                };
                bt_take(root, field);
            }
            // 未知 op 静默跳过（向前兼容：旧版后端遇到新指令不报错）
            _ => {}
        }
    }
}

/// 将 OpenAI 风格的 `web_search: true` 转换为目标平台的联网搜索参数。
/// 火山方舟统一使用 `tools: [{"type": "web_search"}]` 格式。
fn convert_web_search(
    result: &mut serde_json::Value,
    original: &serde_json::Value,
    target_type: &str,
) {
    if !original
        .get("web_search")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        return;
    }
    match target_type {
        "volcengine" | "volcengine_image" => {
            result["tools"] = serde_json::json!([{"type": "web_search"}]);
            if let Some(obj) = result.as_object_mut() {
                obj.remove("web_search");
            }
        }
        "gemini" | "gemini_image" => {
            result["tools"] = serde_json::json!([{"google_search": {}}]);
            if let Some(obj) = result.as_object_mut() {
                obj.remove("web_search");
            }
        }
        _ => {}
    }
}

// ── 鉴权 Header 构建 ──────────────────────────────────────────

/// 受保护请求头键：允许渠道分组覆写会破坏鉴权或协议，命中即跳过
fn is_protected_extra_header(name: &str) -> bool {
    let n = name.trim().to_ascii_lowercase();
    if n.starts_with("x-tc-") {
        return true;
    }
    matches!(
        n.as_str(),
        "authorization"
            | "x-api-key"
            | "anthropic-version"
            | "x-api-resource-id"
            | "x-dashscope-async"
            | "content-type"
            | "content-length"
            | "host"
            | "cookie"
    )
}

/// 把渠道分组的自定义请求头追加到鉴权头末尾。
/// 跳过空名称、受保护键、名或值含 CR/LF 的条目（防 header 注入），并打 warn 留痕。
fn append_extra_headers(headers: &mut Vec<(String, String)>, extra: &[(String, String)]) {
    for (name, value) in extra {
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        if is_protected_extra_header(name) {
            tracing::warn!("[Forward] 自定义请求头命中受保护键，已跳过 name='{}'", name);
            continue;
        }
        if name.chars().any(|c| c == '\r' || c == '\n')
            || value.chars().any(|c| c == '\r' || c == '\n')
        {
            tracing::warn!("[Forward] 自定义请求头含换行符，已跳过 name='{}'", name);
            continue;
        }
        headers.push((name.to_string(), value.clone()));
    }
}

/// 根据 auth_type 构建请求 Headers
pub fn build_auth_headers(resolved: &ResolvedForward, api_key: &str, is_post: bool) -> Vec<(String, String)> {
    let mut headers = match resolved.auth_type.as_str() {
        "x-api-key" => vec![
            ("x-api-key".to_string(), api_key.to_string()),
            ("anthropic-version".to_string(), "2023-06-01".to_string()),
        ],
        "query_key" => vec![], // key 已在 URL 中
        // 火山方舟语音合成 TTS V3：X-Api-Key 鉴权 + X-Api-Resource-Id 指定模型版本
        "volcengine_tts" => vec![("X-Api-Key".to_string(), api_key.to_string())],
        _ => {
            // 可灵旧协议(kling)：AccessKey:SecretKey → JWT；新协议(kling_video)：官方 API Key 直传 Bearer
            if resolved.target_type == "kling" {
                if let Some(token) = generate_kling_jwt(api_key) {
                    vec![("Authorization".to_string(), format!("Bearer {}", token))]
                } else {
                    tracing::warn!(
                        "[Kling Auth] JWT 生成失败，将直接使用 api_key 作为 Bearer Token"
                    );
                    vec![("Authorization".to_string(), format!("Bearer {}", api_key))]
                }
            } else {
                vec![("Authorization".to_string(), format!("Bearer {}", api_key))]
            }
        }
    };
    // DashScope 异步视频任务需要 X-DashScope-Async: enable，且只能在 POST 提交阶段加入，GET 轮询阶段加入会报错
    if resolved.target_type == "dashscope" && is_post {
        headers.push(("X-DashScope-Async".to_string(), "enable".to_string()));
    }
    append_extra_headers(&mut headers, &resolved.extra_headers);
    headers
}

/// 统一为上游 POST 请求应用鉴权头并设置请求体。
/// 封装所有厂商的认证差异（Bearer/JWT/TC3-HMAC-SHA256/火山引擎 V4 等），
/// 调用方只需传入 builder，无需关心具体协议实现。
///
/// 签名类厂商（腾讯云/即梦）：内部用 .body() 发送已签名 body，确保签名一致。
/// 其他厂商：内部用 .json() 序列化 body。
pub fn apply_request_auth(
    mut builder: reqwest::RequestBuilder,
    resolved: &ResolvedForward,
    api_key: &str,
    upstream_body: &mut serde_json::Value,
    base_url: &str,
) -> reqwest::RequestBuilder {
    match resolved.target_type.as_str() {
        "tencent_vod_image" | "tencent_vod_video" => {
            let action = if resolved.target_type == "tencent_vod_image" {
                "CreateAigcImageTask"
            } else {
                "CreateAigcVideoTask"
            };
            let (ak, sk, sub_app_id) = parse_tencent_vod_key(api_key);
            upstream_body["SubAppId"] = serde_json::json!(sub_app_id);
            let signed_body = serde_json::to_string(upstream_body).unwrap_or_default();
            for (k, v) in build_tencent_vod_headers(ak, sk, action, &signed_body) {
                builder = builder.header(k, v);
            }
            // 自定义头不参与 TC3 签名，签名头之后追加
            let mut extra = Vec::new();
            append_extra_headers(&mut extra, &resolved.extra_headers);
            for (k, v) in extra {
                builder = builder.header(k, v);
            }
            builder.body(signed_body)
        }
        "jimeng_image" | "jimeng_video" => {
            let (ak, sk) = parse_jimeng_key(api_key);
            let signed_body = serde_json::to_string(upstream_body).unwrap_or_default();
            let mut signed_headers =
                build_jimeng_headers(ak, sk, "CVSync2AsyncSubmitTask", &signed_body, base_url);
            // 自定义头不参与火山 V4 签名，签名头之后追加
            append_extra_headers(&mut signed_headers, &resolved.extra_headers);
            for (k, v) in signed_headers {
                builder = builder.header(k, v);
            }
            builder.body(signed_body)
        }
        _ => {
            let auth_headers = build_auth_headers(resolved, api_key, true);
            for (k, v) in &auth_headers {
                builder = builder.header(k, v);
            }
            builder.json(upstream_body)
        }
    }
}

/// 统一检测上游 POST 响应的 body 级错误（HTTP 200 但业务失败）。
/// 腾讯云/即梦等厂商 HTTP 状态码始终返回 200，错误信息在 body 中。
/// 返回 Some((错误响应JSON字符串, 转换后的response_content_str)) 表示有错误，None 表示正常。
///
/// 此函数在预扣费之前调用，避免"先扣费再退款"的冗余流程。
pub fn check_upstream_post_error(
    _target_type: &str,
    response_body: &str,
    category: &str,
    is_openai_compat: bool,
) -> (String, Option<String>) {
    let v: serde_json::Value = serde_json::from_str(response_body).unwrap_or_default();
    if super::response_formatter::is_upstream_error_response(&v) {
        if is_openai_compat {
            // OpenAI 兼容请求：通过 format_openai 把错误转换为标准 OpenAI 格式 JSON 返回
            let formatted =
                super::response_formatter::format_openai(category, response_body, false, None);
            (formatted.clone(), Some(formatted))
        } else {
            // 官方原生请求：报错格式原样返回不能转为 OpenAI，但仍需提供 Some(response_body) 触发拦截退费
            (response_body.to_string(), Some(response_body.to_string()))
        }
    } else {
        (response_body.to_string(), None)
    }
}

// ── 默认转发配置（无规则时的 OpenAI 透传）─────────────────────

/// 构建 ResolvedForward，仅需指定 target_type / upstream_path / auth_type，
/// 其余字段自动继承 Default 值（asset_convert=false, poll_path=None 等）。
/// 新增字段只需更新 Default impl，无需修改此函数。
pub fn make_forward(target_type: &str, upstream_path: &str, auth_type: &str) -> ResolvedForward {
    ResolvedForward {
        target_type: target_type.to_string(),
        upstream_path: upstream_path.to_string(),
        auth_type: auth_type.to_string(),
        ..Default::default()
    }
}

/// 获取默认的 OpenAI 格式转发配置
pub fn default_openai_forward(entry_path: &str) -> ResolvedForward {
    make_forward("openai", entry_path, "bearer")
}

/// 从转发规则的 config JSON 解析出 ResolvedForward。
///
/// 这是唯一需要随 ResolvedForward 字段新增而修改的解析入口。
/// 供 resolve_forward_rule() 与 test_channel 等场景共用，消除重复解析代码。
///
/// - `config`        : 已解析的规则配置 JSON（来自 forward_rules.config_json）
/// - `category_path` : 当前类别对应的 OpenAI 基准路径（如 "/v1/chat/completions"），
///                     用于 path_rewrite 的 old→new 路径替换
/// - `eid`           : 转发规则 EID（存入日志，避免二次查库）
/// - `mid`           : 关联模型的系统 mid（可选）
pub fn parse_forward_config(
    config: &serde_json::Value,
    category_path: &str,
    eid: &str,
    mid: Option<String>,
) -> ResolvedForward {
    // path_rewrite: 始终以 category_path 作为模板进行替换，
    // 保证不管真实入口是什么，向上游转发的 URL 都遵循规则配置
    let upstream_path = if let Some(pr) = config.get("path_rewrite") {
        let old = pr.get("old").and_then(|v| v.as_str()).unwrap_or("");
        let new = pr.get("new").and_then(|v| v.as_str()).unwrap_or("");
        if !old.is_empty() && category_path.contains(old) {
            category_path.replace(old, new)
        } else if !new.is_empty() {
            new.to_string()
        } else {
            category_path.to_string()
        }
    } else {
        category_path.to_string()
    };
    let comfyui_server_ids = parse_comfyui_server_ids(config);
    ResolvedForward {
        target_type: config
            .get("target_type")
            .and_then(|v| v.as_str())
            .unwrap_or("openai")
            .to_string(),
        upstream_path,
        // auth_type: 优先取 config 显式配置；缺失时默认 bearer（兼容 OpenAI 及第三方中转站）
        // 注意：target_type 描述请求/响应格式，auth_type 取决于上游鉴权方式，两者无必然关联
        auth_type: config
            .get("auth_type")
            .and_then(|v| v.as_str())
            .unwrap_or("bearer")
            .to_string(),
        asset_convert: config
            .get("asset_convert")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        asset_convert_ns: config
            .get("asset_convert_ns")
            .and_then(|v| v.as_str())
            .unwrap_or("asset_manager")
            .to_string(),
        upstream_asset_convert: config
            .get("upstream_asset_convert")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        // 缺省不在此处填值：推导在调用点（video.rs）做，保证规则里显式配的值永远压过推导
        upstream_asset_binding_id: config
            .get("upstream_asset_binding_id")
            .and_then(|v| v.as_i64()),
        comfyui_workflow_id: config.get("comfyui_workflow_id").and_then(|v| v.as_i64()),
        comfyui_server_id: comfyui_server_ids.first().copied(),
        comfyui_server_ids,
        comfyui_dispatch: config
            .get("comfyui_dispatch")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string()),
        poll_path: config
            .get("poll_path")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        asset_moderation: config
            .get("moderation")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        eid: eid.to_string(),
        mid,
        is_cascade: config
            .get("is_cascade")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        // 缺省 true：与历史「720p←480 必裁」一致；显式 false 跳过裁剪
        crop_480p: config
            .get("crop_480p")
            .and_then(|v| v.as_bool())
            .unwrap_or(true),
        content_to_prompt: config
            .get("content_to_prompt")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        res_mul: parse_res_mul(config),
        res_enhance: parse_res_str_map(config, "res_enhance"),
        res_base: parse_res_str_map(config, "res_base"),
        res_scene: parse_res_str_map(config, "res_scene"),
        body_transform: parse_body_transform(config),
        // 不来自转发规则：由 resolve_forward_rule 按选中渠道分组填入
        extra_headers: Vec::new(),
        default_voice: config
            .get("default_voice")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
    }
}

/// 解析 config_json.body_transform 声明式转换指令数组。
/// 非法条目（非对象/无 op）直接丢弃，不阻断其它指令。
fn parse_body_transform(config: &serde_json::Value) -> Vec<BodyTransformOp> {
    let Some(arr) = config.get("body_transform").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            let op = item.get("op").and_then(|v| v.as_str()).unwrap_or("");
            if op.is_empty() {
                return None;
            }
            Some(BodyTransformOp {
                op: op.to_string(),
                from: item
                    .get("from")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
                to: item
                    .get("to")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
                field: item
                    .get("field")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
                template: item.get("template").and_then(|v| v.as_str()).map(str::to_string),
                value: item.get("value").cloned(),
                to_type: item
                    .get("to_type")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
                remove_sources: item.get("remove_sources").and_then(|v| v.as_bool()),
            })
        })
        .collect()
}

// ── 域名智能推断（无转发规则时的自动识别）─────────────────────

/// 根据 channel base_url 域名自动推断正确的转发配置。
/// 当模型未绑定转发规则时使用，避免把火山/Google/Anthropic 请求
/// 错误地按 OpenAI 路径透传。
pub fn infer_forward_from_base_url(
    base_url: &str,
    category: &str,
    db_model: Option<&crate::models::Model>,
) -> ResolvedForward {
    let url_lower = base_url.to_lowercase();

    // 阿里百炼 DashScope
    if url_lower.contains("dashscope") {
        return match category {
            "视频" => {
                let mut r = make_forward(
                    "dashscope",
                    "/api/v1/services/aigc/video-generation/video-synthesis",
                    "bearer",
                );
                r.poll_path = Some("/api/v1/tasks/${task_id}".to_string());
                r
            }
            "图片" => make_forward(
                "dashscope_image",
                "/api/v1/services/aigc/multimodal-generation/generation",
                "bearer",
            ),
            "向量" => make_forward("openai", "/compatible-mode/v1/embeddings", "bearer"),
            "排序" => make_forward("openai", "/compatible-api/v1/reranks", "bearer"),
            _ => default_openai_forward(match category {
                "聊天" => "/v1/chat/completions",
                "图片" => "/v1/images/generations",
                _ => "/v1/chat/completions",
            }),
        };
    }

    // 火山引擎 AI MediaKit 视频画质增强 (mediakit.cn-beijing.volces.com)
    #[cfg(feature = "plugin_volcengine_enhance")]
    {
        if url_lower.contains("mediakit") {
            let mut r = make_forward(
                "volcengine_media_enhance",
                "/api/v1/tools/enhance-video",
                "bearer",
            );
            r.poll_path = Some("/api/v1/tasks/${task_id}".to_string());
            if let Some(m) = db_model {
                r.mid = Some(m.mid.clone());
                resolve_volcengine_media_enhance_path(&mut r, &m.model_id);
            }
            return r;
        }
    }

    // 火山豆包语音合成（openspeech.bytedance.com，独立域名）
    // 必须优先于通用 volcengine 匹配
    if url_lower.contains("openspeech.bytedance.com") {
        return make_forward(
            "volcengine_tts",
            "/api/v3/tts/unidirectional/sse",
            "volcengine_tts",
        );
    }

    // 即梦AI（火山引擎 CV 视觉服务）
    // 注意：visual.volcengineapi.com 包含 "volcengine" 子串，必须优先于火山方舟通用匹配
    if url_lower.contains("visual.volcengineapi.com") {
        return match category {
            "图片" => make_forward("jimeng_image", "/", "jimeng"),
            "视频" => make_forward("jimeng_video", "/", "jimeng"),
            _ => default_openai_forward("/v1/chat/completions"),
        };
    }

    if url_lower.contains("volces.com") || url_lower.contains("volcengine") {
        match category {
            "图片" => make_forward("volcengine_image", "/api/v3/images/generations", "bearer"),
            "视频" => make_forward("volcengine", "/api/v3/contents/generations/tasks", "bearer"),
            _ => make_forward("volcengine_chat", "/api/v3/chat/completions", "bearer"),
        }
    } else if url_lower.contains("googleapis.com") || url_lower.contains("generativelanguage") {
        let tt = if category == "图片" {
            "gemini_image"
        } else {
            "gemini"
        };
        make_forward(tt, "/v1beta/models/${model}:generateContent", "query_key")
    } else if url_lower.contains("anthropic.com") {
        make_forward("anthropic", "/v1/messages", "x-api-key")
    } else if url_lower.contains("klingai.com") {
        match category {
            "视频" => make_forward("kling", "/v1/videos/text2video", "bearer"),
            "图片" => make_forward("kling", "/v1/images/generations", "bearer"),
            _ => default_openai_forward("/v1/chat/completions"),
        }
    } else if url_lower.contains("minimaxi.com") {
        match category {
            "视频" => {
                let mut r = make_forward("minimax_video", "/v2/video_generation", "bearer");
                r.poll_path = Some("/v2/query/video_generation/${task_id}".to_string());
                r
            }
            "图片" => make_forward("minimax_image", "/v1/image_generation", "bearer"),
            _ => default_openai_forward("/v1/chat/completions"),
        }
    } else if url_lower.contains("atptoken.ai") {
        if category == "视频" {
            let mut r = make_forward(
                "atp_video",
                "/omni/media/v1/contents/generations/tasks",
                "bearer",
            );
            r.poll_path = Some("/omni/media/v1/contents/generations/tasks/${task_id}".to_string());
            r
        } else {
            default_openai_forward(super::proxy::category_endpoint(Some(category)))
        }
    } else if url_lower.contains("tencentcloudapi.com") {
        match category {
            "图片" => make_forward("tencent_vod_image", "/", "tencent_vod"),
            "视频" => make_forward("tencent_vod_video", "/", "tencent_vod"),
            _ => default_openai_forward("/v1/chat/completions"),
        }
    } else {
        default_openai_forward(super::proxy::category_endpoint(Some(category)))
    }
}

// ── SSE 流式转换 ──────────────────────────────────────────────

/// 根据 target_type 转换 SSE 数据行为 OpenAI 格式
pub fn transform_sse_line(target_type: &str, line: &str, model: &str) -> Option<String> {
    if !line.starts_with("data: ") {
        return None;
    }
    let data = &line[6..];
    if data == "[DONE]" {
        return None;
    }

    match target_type {
        "anthropic" => transform_anthropic_sse(data, model),
        "gemini" => transform_gemini_sse(data, model),
        _ => Some(data.to_string()), // OpenAI 兼容直接透传
    }
}

fn transform_anthropic_sse(data: &str, model: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(data).ok()?;
    let event_type = v.get("type")?.as_str()?;
    if event_type == "content_block_delta" {
        let text = v.get("delta")?.get("text")?.as_str()?;
        return serde_json::to_string(&create_openai_chunk(text, model)).ok();
    }
    None
}

fn transform_gemini_sse(data: &str, model: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(data).ok()?;

    // 文字内容 chunk（candidates[0].content.parts[0].text）
    let text_chunk = v
        .get("candidates")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("content"))
        .and_then(|c| c.get("parts"))
        .and_then(|p| p.get(0))
        .and_then(|p| p.get("text"))
        .and_then(|t| t.as_str())
        .and_then(|text| serde_json::to_string(&create_openai_chunk(text, model)).ok());

    // usage chunk（usageMetadata 存在时才输出，含 prompt_tokens_details.cached_tokens）
    let usage_chunk = v.get("usageMetadata").and_then(|meta| {
        let prompt = meta
            .get("promptTokenCount")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let total = meta
            .get("totalTokenCount")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let completion = (total - prompt).max(0);
        let cached = meta
            .get("cachedContentTokenCount")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let mut usage = serde_json::json!({
            "prompt_tokens": prompt,
            "completion_tokens": completion,
            "total_tokens": total,
        });
        if cached > 0 {
            usage["prompt_tokens_details"] = serde_json::json!({"cached_tokens": cached});
        }
        serde_json::to_string(&serde_json::json!({
            "id": uuid::Uuid::new_v4().to_string(),
            "object": "chat.completion.chunk",
            "created": chrono::Utc::now().timestamp(),
            "model": model,
            "choices": [],
            "usage": usage
        }))
        .ok()
    });

    match (text_chunk, usage_chunk) {
        (Some(t), Some(u)) => Some(format!("{}\n\ndata: {}", t, u)),
        (Some(t), None) => Some(t),
        (None, Some(u)) => Some(u),
        (None, None) => None,
    }
}

fn create_openai_chunk(text: &str, model: &str) -> serde_json::Value {
    serde_json::json!({
        "id": uuid::Uuid::new_v4().to_string(),
        "object": "chat.completion.chunk",
        "created": chrono::Utc::now().timestamp(),
        "model": model,
        "choices": [{
            "index": 0,
            "delta": {"role": "assistant", "content": text},
            "finish_reason": null
        }]
    })
}

// ── 阿里百炼 DashScope 图像请求体构建器 ─────────────────────────
//
// 将 OpenAI 风格的参数转换为 DashScope /api/v1/services/aigc/text2image/image-synthesis 格式。
// 参考文档：https://help.aliyun.com/zh/model-studio/user-guide/wanx-v2-text-to-image-api-reference

fn build_dashscope_image_body(model: &str, body: &serde_json::Value) -> serde_json::Value {
    // ── 直通模式 ──
    if body.get("input").is_some() {
        let mut fwd = body.clone();
        fwd["model"] = serde_json::json!(model);
        return fwd;
    }

    // ── 转换模式 ──
    let mut input = serde_json::Map::new();

    // 优先处理 messages (支持多模态及万相 2.7/千问 2.0 格式)
    if let Some(msgs) = body.get("messages").and_then(|m| m.as_array()) {
        let mut dashscope_msgs = Vec::new();
        for msg in msgs {
            let role = msg.get("role").and_then(|r| r.as_str()).unwrap_or("user");
            let mut dash_content = Vec::new();

            if let Some(content) = msg.get("content") {
                if let Some(text) = content.as_str() {
                    dash_content.push(serde_json::json!({ "text": text }));
                } else if let Some(arr) = content.as_array() {
                    for item in arr {
                        if let Some(t) = item.get("type").and_then(|v| v.as_str()) {
                            if t == "text" {
                                if let Some(txt) = item.get("text").and_then(|v| v.as_str()) {
                                    dash_content.push(serde_json::json!({ "text": txt }));
                                }
                            } else if t == "image_url" {
                                if let Some(url) = item
                                    .get("image_url")
                                    .and_then(|v| v.get("url"))
                                    .and_then(|v| v.as_str())
                                {
                                    dash_content.push(serde_json::json!({ "image": url }));
                                }
                            }
                        } else if let Some(_url) = item.get("image").and_then(|v| v.as_str()) {
                            // 兼容阿里原生传入的 {"image": "..."}
                            dash_content.push(item.clone());
                        } else if let Some(_txt) = item.get("text").and_then(|v| v.as_str()) {
                            dash_content.push(item.clone());
                        }
                    }
                }
            }
            dashscope_msgs.push(serde_json::json!({
                "role": role,
                "content": dash_content
            }));
        }
        input.insert("messages".to_string(), serde_json::json!(dashscope_msgs));
    } else {
        // 强制包装为 messages 结构，不使用快捷 prompt 字段
        let prompt = body
            .get("prompt")
            .and_then(|v| v.as_str())
            .unwrap_or("Generate an image");
        let mut dash_content = Vec::new();

        // 支持顶层 image / image_urls 参数，确保图片先于文本内容
        for url in &collect_image_urls(body, &["image", "image_urls"]) {
            dash_content.push(serde_json::json!({ "image": url }));
        }

        dash_content.push(serde_json::json!({ "text": prompt }));

        input.insert(
            "messages".to_string(),
            serde_json::json!([
                {
                    "role": "user",
                    "content": dash_content
                }
            ]),
        );
    }

    let mut params = serde_json::Map::new();

    // negative_prompt 移入 parameters
    if let Some(np) = body.get("negative_prompt").and_then(|v| v.as_str()) {
        params.insert("negative_prompt".to_string(), serde_json::json!(np));
    }

    // n -> n
    if let Some(n) = body.get("n").and_then(|v| v.as_i64()) {
        params.insert("n".to_string(), serde_json::json!(n));
    }

    // size -> size (1024x1024 -> 1024*1024)
    if let Some(size) = body.get("size").and_then(|v| v.as_str()) {
        params.insert(
            "size".to_string(),
            serde_json::json!(size.replace("x", "*")),
        );
    }

    // style/quality/prompt_extend/watermark
    let passthrough = ["style", "quality", "prompt_extend", "watermark", "seed"];
    for &key in &passthrough {
        if let Some(val) = body.get(key) {
            params.insert(key.to_string(), val.clone());
        }
    }

    serde_json::json!({
        "model": model,
        "input": input,
        "parameters": params
    })
}

// ── 阿里百炼 DashScope 视频请求体构建器 ─────────────────────────
//
// 将 OpenAI 风格的扁平参数转换为 DashScope /api/v1/services/aigc/video-generation/video-synthesis 格式。
// 参考文档：https://help.aliyun.com/zh/model-studio/text-to-video-api-reference
//
// DashScope 请求格式：
//   { "model": "...", "input": { "prompt": "...", "media": [...] }, "parameters": { "resolution": "720P", ... } }
// media.type：first_frame / reference_image / reference_video（r2v）/ video（videoedit 等）

/// DashScope parameters 内的合法参数白名单
const DASHSCOPE_PARAM_KEYS: &[&str] = &[
    "resolution",
    "ratio",
    "duration",
    "prompt_extend",
    "watermark",
    "seed",
    "audio",
];

/// 构建阿里百炼 DashScope 视频生成请求体
fn build_dashscope_video_body(model: &str, body: &serde_json::Value) -> serde_json::Value {
    // 已有 input：官方 DashScope 体直通，仅替换 model，不改用户参数
    if body.get("input").is_some() {
        let mut fwd = body.clone();
        fwd["model"] = serde_json::json!(model);
        return fwd;
    }

    // OpenAI 扁平参数 → input/parameters
    let prompt = body
        .get("prompt")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let mut input = serde_json::json!({ "prompt": prompt });
    if let Some(np) = body.get("negative_prompt").and_then(|v| v.as_str()) {
        input["negative_prompt"] = serde_json::json!(np);
    }
    // audio_url：官方字段直接透传
    if let Some(au) = body.get("audio_url").and_then(|v| v.as_str()) {
        input["audio_url"] = serde_json::json!(au);
    }

    // ── media 组装 ──────────────────────────────────────────────
    // 优先级：body.media（已是官方格式，直透）> OpenAI 扁平字段
    if let Some(media) = body.get("media").filter(|v| v.is_array()) {
        input["media"] = media.clone();
    } else {
        // 快乐小马（happyhorse）模型：视频 type 使用 "video"；其他模型统一使用 "reference_video"
        let is_happyhorse = model.to_ascii_lowercase().contains("happyhorse");
        let video_type = if is_happyhorse { "video" } else { "reference_video" };
        let mut media: Vec<serde_json::Value> = Vec::new();

        // 图片 → first_frame / last_frame / reference_image（按数量推断）
        let arr_images = collect_media_values(body, &["images", "image_urls"]);
        if !arr_images.is_empty() {
            let defaults = infer_image_default_roles(arr_images.len());
            for (i, item) in arr_images.iter().enumerate() {
                let default_role = defaults.get(i).copied().unwrap_or("reference_image");
                let (url, role) = parse_media_item(item, default_role);
                if let Some(u) = url.filter(|u| !u.is_empty()) {
                    media.push(serde_json::json!({ "type": role, "url": u }));
                }
            }
        }

        // 视频 → reference_video（其他模型）/ video（happyhorse）
        for item in &collect_media_values(body, &["videos"]) {
            let (url, role) = parse_media_item(item, video_type);
            if let Some(u) = url.filter(|u| !u.is_empty()) {
                media.push(serde_json::json!({ "type": role, "url": u }));
            }
        }

        // 音频 → audio
        for item in &collect_media_values(body, &["audios"]) {
            let (url, role) = parse_media_item(item, "reference_audio");
            if let Some(u) = url.filter(|u| !u.is_empty()) {
                media.push(serde_json::json!({ "type": role, "url": u }));
            }
        }

        // 文件 → file（通用，模型自动识别意图）
        for item in &collect_media_values(body, &["files"]) {
            let (url, role) = parse_media_item(item, "file");
            if let Some(u) = url.filter(|u| !u.is_empty()) {
                media.push(serde_json::json!({ "type": role, "url": u }));
            }
        }

        // 网页链接 → webpage
        for item in &collect_media_values(body, &["links"]) {
            let (url, role) = parse_media_item(item, "link");
            if let Some(u) = url.filter(|u| !u.is_empty()) {
                media.push(serde_json::json!({ "type": role, "url": u }));
            }
        }

        if !media.is_empty() {
            input["media"] = serde_json::json!(media);
        }
    }

    let mut params = serde_json::Map::new();
    for key in DASHSCOPE_PARAM_KEYS {
        if let Some(v) = body.get(*key) {
            params.insert(key.to_string(), v.clone());
        }
    }
    // size → resolution；统一大写（DashScope 接受 720P/1080P）
    if !params.contains_key("resolution") {
        if let Some(size) = body.get("size").and_then(|v| v.as_str()) {
            params.insert("resolution".to_string(), serde_json::json!(size.to_uppercase()));
        }
    } else if let Some(res) = params.get("resolution").and_then(|v| v.as_str()) {
        params.insert("resolution".to_string(), serde_json::json!(res.to_uppercase()));
    }
    params.entry("resolution".to_string()).or_insert(serde_json::json!("720P"));
    params.entry("duration".to_string()).or_insert(serde_json::json!(5));
    // generate_audio → parameters.audio（params 中无 audio 时生效，非 bool 强转）
    if !params.contains_key("audio") {
        if let Some(ga) = body.get("generate_audio") {
            let enabled = ga.as_bool().unwrap_or(false) || ga.as_str() == Some("true");
            params.insert("audio".to_string(), serde_json::json!(enabled));
        }
    }

    let mut result = serde_json::json!({ "model": model, "input": input });
    if !params.is_empty() {
        result["parameters"] = serde_json::Value::Object(params);
    }
    result
}

// ── ATP Token 视频请求体构建器 ─────────────────────────────────
//
// 将 OpenAI 扁平参数 或 阿里百炼 DashScope input/parameters 参数
// 转换为 ATP Token /omni/media/v1/contents/generations/tasks 所需格式。
// 参考文档：https://atptoken.ai/zh-cn/docs/media-video
//
// 兼容策略（三级）：
//   Level 3 — body 已有符合规范的 content[] → 直通
//   Level 2 — DashScope input/parameters 格式 → 提取标准字段
//   Level 1 — OpenAI 扁平格式 → 按字段语义映射

/// 构建 ATP Token 视频生成 API 请求体（omni media task 格式）
/// 兼容 OpenAI 和 阿里百炼 DashScope，复用已有公共媒体工具函数
/// 参考文档：https://atptoken.ai/zh-cn/docs/media-video
fn build_atp_video_body(model: &str, body: &serde_json::Value) -> serde_json::Value {
    let mut result = serde_json::Map::new();
    result.insert("model".to_string(), serde_json::json!(model));

    // 检测 DashScope 格式（body 含 input/parameters 字段）
    let ds_input = body.get("input").and_then(|v| v.as_object());
    let ds_params = body.get("parameters").and_then(|v| v.as_object());

    // ── 构建 content[] ──
    let content_items: Vec<serde_json::Value> =
        if let Some(arr) = body.get("content").and_then(|v| v.as_array()) {
            // Level 3：已有 content 数组直通（ATP 原生格式）
            arr.iter().filter(|v| v.is_object()).cloned().collect()
        } else {
            let mut items = Vec::new();

            // prompt：DashScope: input.prompt；OpenAI: 顶层 prompt
            let prompt = ds_input
                .and_then(|i| i.get("prompt"))
                .or_else(|| body.get("prompt"))
                .and_then(|v| v.as_str())
                .unwrap_or("");

            // 文本 prompt
            if !prompt.is_empty() {
                items.push(serde_json::json!({ "type": "text", "text": prompt }));
            }

            // DashScope 格式：input 和 input.media[] 同时存在才走此路径
            // OpenAI 格式：顶层 images/image_urls/video_url 字段
            if let Some(media_arr) = ds_input
                .and_then(|i| i.get("media"))
                .and_then(|v| v.as_array())
            {
                // DashScope input.media = [{type, url}, ...]
                // type：first_frame / last_frame / reference_image / video / reference_video
                for item in media_arr {
                    let media_type = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    let url = item.get("url").and_then(|v| v.as_str()).unwrap_or("");
                    if url.is_empty() {
                        continue;
                    }
                    match media_type {
                        "first_frame" | "last_frame" | "reference_image" => {
                            items.push(serde_json::json!({
                                "type": "image_url",
                                "image_url": { "url": url },
                                "role": media_type
                            }));
                        }
                        "video" | "reference_video" => {
                            items.push(serde_json::json!({
                                "type": "video_url",
                                "video_url": { "url": url }
                            }));
                        }
                        _ => items.push(item.clone()),
                    }
                }
            } else {
                // OpenAI 格式：图片（images / image_urls），按数量推断 role
                let arr_images = collect_media_values(body, &["images", "image_urls"]);
                if !arr_images.is_empty() {
                    let defaults = infer_image_default_roles(arr_images.len());
                    for (idx, item) in arr_images.iter().enumerate() {
                        let default_role = defaults.get(idx).copied().unwrap_or("reference_image");
                        let (url, role) = parse_media_item(item, default_role);
                        if let Some(u) = url.filter(|u| !u.is_empty()) {
                            items.push(serde_json::json!({
                                "type": "image_url",
                                "image_url": { "url": u },
                                "role": role
                            }));
                        }
                    }
                }

                // OpenAI 格式：视频（videos），不带 role
                for item in &collect_media_values(body, &["videos"]) {
                    let (url, _) = parse_media_item(item, "");
                    if let Some(u) = url.filter(|u| !u.is_empty()) {
                        items.push(
                            serde_json::json!({ "type": "video_url", "video_url": { "url": u } }),
                        );
                    }
                }
            }

            items
        };

    result.insert("content".to_string(), serde_json::json!(content_items));

    // ── 分辨率与比例（原值透传） ──
    if let Some(res) = ds_params
        .and_then(|p| p.get("resolution"))
        .or_else(|| body.get("resolution"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        result.insert("resolution".to_string(), serde_json::json!(res));
    }
    if let Some(rat) = ds_params
        .and_then(|p| p.get("ratio").or_else(|| p.get("aspect_ratio")))
        .or_else(|| body.get("ratio"))
        .or_else(|| body.get("aspect_ratio"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        result.insert("ratio".to_string(), serde_json::json!(rat));
    }

    // ── 控场参数（duration 必须存在，缺省兜底 5 保证计费正常） ──
    let duration = ds_params
        .and_then(|p| p.get("duration"))
        .or_else(|| body.get("duration"))
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
        .unwrap_or(5);
    result.insert("duration".to_string(), serde_json::json!(duration));

    if let Some(wm) = ds_params
        .and_then(|p| p.get("watermark"))
        .or_else(|| body.get("watermark"))
        .and_then(|v| v.as_bool())
    {
        result.insert("watermark".to_string(), serde_json::json!(wm));
    }
    if let Some(s) = ds_params
        .and_then(|p| p.get("seed"))
        .or_else(|| body.get("seed"))
        .and_then(|v| v.as_i64())
    {
        result.insert("seed".to_string(), serde_json::json!(s));
    }
    if let Some(ga) = ds_params
        .and_then(|p| p.get("generate_audio"))
        .or_else(|| body.get("generate_audio"))
        .and_then(|v| v.as_bool())
    {
        result.insert("generate_audio".to_string(), serde_json::json!(ga));
    }

    serde_json::Value::Object(result)
}

// ── 火山方舟视频/图片请求体构建器 ──────────────────────────────
//

// 将 OpenAI 风格的扁平参数转换为火山方舟 /api/v3/contents/generations/tasks 所需的结构化格式。
// 参考文档：https://www.volcengine.com/docs/82379/1520757
//
// 设计原则（三级兼容）：
//   Level 3 — body 中已有 content 数组 → 原样直通，仅替换 model
//   Level 2 — images/videos/audios 元素为 {url, role} 对象 → 复用 role
//   Level 1 — images/videos/audios 元素为纯 URL 字符串 → 按数量智能推断 role
//
// 控制参数（resolution, duration, watermark 等）→ 顶层 key 数据驱动直通
// 新增参数只需在 PASSTHROUGH_KEYS 中追加，零侵入式扩展

/// 火山方舟视频/图片接口的「控制参数白名单」
/// 在用户请求体中出现即原样透传到火山上游请求体，扩展时追加一行即可。
const VOLCENGINE_CONTENT_PASSTHROUGH_KEYS: &[&str] = &[
    // 画面控制
    "ratio",      // 宽高比，如 "16:9", "4:3"
    "resolution", // 分辨率，如 "480p", "720p", "1080p"
    // 视频控制
    "duration",     // 视频时长（秒），如 5, 10
    "camera_fixed", // 是否固定摄像头
    "seed",         // 随机种子
    // 音频/水印/末帧
    "generate_audio",    // 是否生成音频 (bool)
    "return_last_frame", // 是否返回末帧 (bool)
    "watermark",         // 是否添加水印 (bool)
    // 流式/回调
    "stream",                   // 是否流式返回
    "callback_url",             // 回调地址
    "service_tier",             // 服务等级（如 flex 离线减半）
    "execution_expires_after",  // 任务超时失效时间 (秒)
    "draft",                    // 是否开启样片模式
    "tools",                    // 调用的工具
    "safety_identifier",        // 终端用户的唯一标识符
    "priority",                 // 请求的执行优先级
    "frames",                   // 生成视频的帧数
    "omni_reference_task_type", // 输出格式
    "output_format",            // 任务类型引导
    "bitrate_mode",             // 控制输出视频的编码码率，文档不体现的内部参数
];

/// 构建火山方舟 /api/v3/contents/generations/tasks 请求体。
///
/// 支持三种输入格式，系统自动识别：
///
/// **简单模式** — images/videos/audios 为纯 URL 字符串数组：
/// ```json
/// {"model": "...", "prompt": "...", "images": ["url1"], "resolution": "720p"}
/// ```
///
/// **高级模式** — 带 role 的结构化对象数组：
/// ```json
/// {"model": "...", "prompt": "...", "images": [{"url": "url1", "role": "first_frame"}]}
/// ```
///
/// **直通模式** — 直接传入火山官方 content 数组：
/// ```json
/// {"model": "...", "content": [{"type": "text", "text": "..."}, ...]}
/// ```
// ── 提取出的公共方法：构建多模态 content 数组 ──
fn build_content_array(body: &serde_json::Value) -> serde_json::Value {
    // ── Level 3：直通模式 ──
    // body 中已包含 content 数组，原样使用
    let content = if let Some(c) = body.get("content").filter(|v| v.is_array()) {
        c.clone()
    } else {
        // ── Level 1 & 2：从 prompt + images/videos/audios 构建 content ──
        let mut parts: Vec<serde_json::Value> = Vec::new();

        // 文本 prompt：提示词必填，不再由平台补默认提示词（由校验函数统一拦截）
        if let Some(prompt) = body["prompt"].as_str().filter(|s| !s.trim().is_empty()) {
            parts.push(serde_json::json!({"type": "text", "text": prompt}));
        }

        // 图片：collect_media_values 统一收集；按数量推断 role
        // 1 张 → first_frame，2 张 → first_frame + last_frame，3+ 张 → reference_image
        let arr_images = collect_media_values(body, &["images", "image_urls"]);
        if !arr_images.is_empty() {
            let defaults = infer_image_default_roles(arr_images.len());
            for (i, item) in arr_images.iter().enumerate() {
                let (url, role) =
                    parse_media_item(item, defaults.get(i).copied().unwrap_or("reference_image"));
                if let Some(u) = url {
                    let mut entry = serde_json::json!({
                        "type": "image_url",
                        "image_url": {"url": u}
                    });
                    entry["role"] = serde_json::json!(role);
                    parts.push(entry);
                }
            }
        }

        // 视频：默认 role = reference_video
        let arr_videos = collect_media_values(body, &["videos"]);
        if !arr_videos.is_empty() {
            for item in &arr_videos {
                let (url, role) = parse_media_item(item, "reference_video");
                if let Some(u) = url {
                    let mut entry = serde_json::json!({
                        "type": "video_url",
                        "video_url": {"url": u}
                    });
                    entry["role"] = serde_json::json!(role);
                    parts.push(entry);
                }
            }
        }

        // 音频：默认 role = reference_audio
        let arr_audios = collect_media_values(body, &["audios"]);
        if !arr_audios.is_empty() {
            for item in &arr_audios {
                let (url, role) = parse_media_item(item, "reference_audio");
                if let Some(u) = url {
                    let mut entry = serde_json::json!({
                        "type": "audio_url",
                        "audio_url": {"url": u}
                    });
                    entry["role"] = serde_json::json!(role);
                    parts.push(entry);
                }
            }
        }

        serde_json::json!(parts)
    };

    // ── 后处理：多模态视频请求中，为缺失 role 的 image_url 自动补充 role ──
    // 火山方舟 API 要求：当 content 中同时包含 video_url 或 audio_url 时，
    // 所有 image_url 元素必须携带 role 字段（如 reference_image），否则提交任务会被拒绝。
    ensure_image_roles_for_multimodal(content)
}

fn build_volcengine_content_body(model: &str, body: &serde_json::Value) -> serde_json::Value {
    let content = build_content_array(body);

    // ── 组装请求体 ──
    let mut result = serde_json::json!({
        "model": model,
        "content": content,
    });

    // ── 数据驱动直通：遍历白名单，存在即透传 ──
    for key in VOLCENGINE_CONTENT_PASSTHROUGH_KEYS {
        if let Some(v) = body.get(*key) {
            result[*key] = v.clone();
        }
    }

    // ── 任务失效时间默认兜底 ──
    if result.get("execution_expires_after").is_none() {
        result["execution_expires_after"] = serde_json::json!(172800);
    }

    result
}

/// 火山方舟视频必填校验（官方契约 + 平台规则）：
/// - 文生视频（无任何媒体项）提示词必填；有图/视频/音频时文本可省略
/// - 时长必填：duration 必须显式传入（取值范围仍交由上游按模型校验）
/// - 样片→正式（content 含 draft_task 引用项）：提示词/素材/时长均由上游自动复用样片，
///   官方契约禁止再传，故两项必填校验整体豁免
pub fn validate_volcengine_video_required_fields(
    resolved: &ResolvedForward,
    upstream_body: &serde_json::Value,
) -> AppResult<()> {
    if resolved.target_type != "volcengine" {
        return Ok(());
    }
    let content = upstream_body.get("content").and_then(|v| v.as_array());
    // 样片→正式视频：content 含 type=="draft_task" 且 draft_task.id 非空的引用项。
    // 此时提示词/参考素材/时长由上游自动复用样片取值，官方禁止再传，两项必填校验整体跳过。
    let has_draft_task = content.is_some_and(|arr| {
        arr.iter().any(|item| {
            item.get("type").and_then(|v| v.as_str()) == Some("draft_task")
                && item
                    .get("draft_task")
                    .and_then(|d| d.get("id"))
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| !s.trim().is_empty())
        })
    });
    if has_draft_task {
        return Ok(());
    }
    let has_text = content.is_some_and(|arr| {
        arr.iter().any(|item| {
            item.get("type").and_then(|v| v.as_str()) == Some("text")
                && item
                    .get("text")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| !s.trim().is_empty())
        })
    });
    let has_media = content.is_some_and(|arr| {
        arr.iter().any(|item| {
            let media_url = match item.get("type").and_then(|v| v.as_str()) {
                Some("image_url") => item.get("image_url"),
                Some("video_url") => item.get("video_url"),
                Some("audio_url") => item.get("audio_url"),
                _ => None,
            };
            media_url
                .and_then(|m| m.get("url"))
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.trim().is_empty())
        })
    });
    if !has_text && !has_media {
        return Err(AppError::BadRequest(
            "提示词必填：文生视频请传 prompt；有图片/视频/音频输入时可在 content 中提供媒体项".to_string(),
        ));
    }
    if upstream_body.get("duration").is_none() {
        return Err(AppError::BadRequest(
            "时长必填：请传 duration（秒）".to_string(),
        ));
    }
    Ok(())
}

// ── MiniMax V2 视频请求体构建器 ─────────────────────────────────

const MINIMAX_VIDEO_PASSTHROUGH_KEYS: &[&str] =
    &["resolution", "ratio", "duration", "callback_url"];

fn build_minimax_video_body(model: &str, body: &serde_json::Value) -> serde_json::Value {
    let content = build_content_array(body);
    let mut result = serde_json::json!({
        "model": model,
        "content": content,
    });
    for key in MINIMAX_VIDEO_PASSTHROUGH_KEYS {
        if let Some(v) = body.get(*key) {
            result[*key] = v.clone();
        }
    }
    // OpenAI watermark → MiniMax aigc_watermark（原生字段优先）
    if let Some(wm) = body.get("aigc_watermark").or_else(|| body.get("watermark")) {
        result["aigc_watermark"] = wm.clone();
    }
    result
}

// ── MiniMax 图片生成请求体构建器（文生图 / 图生图）────────────────
// 官方参数大多与 OpenAI 同名；仅少数需映射：size/ratio→aspect_ratio、
// watermark→aigc_watermark、b64_json→base64、image→subject_reference。

const MINIMAX_IMAGE_PASSTHROUGH_KEYS: &[&str] = &[
    "prompt",
    "aspect_ratio",
    "width",
    "height",
    "n",
    "seed",
    "style",
    "prompt_optimizer",
    "aigc_watermark",
    "subject_reference",
    "response_format",
];

fn build_minimax_image_body(model: &str, body: &serde_json::Value) -> serde_json::Value {
    let mut result = serde_json::json!({ "model": model });

    // 1. 官方字段透传（原生优先，支持官方参数直调）
    for key in MINIMAX_IMAGE_PASSTHROUGH_KEYS {
        if let Some(v) = body.get(*key) {
            if !v.is_null() {
                result[*key] = v.clone();
            }
        }
    }

    // 2. OpenAI size / ratio → aspect_ratio（官方 aspect_ratio 或 width+height 优先）
    let has_wh = result.get("width").is_some() && result.get("height").is_some();
    if result.get("aspect_ratio").is_none() && !has_wh {
        if let Some(r) = body
            .get("ratio")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            result["aspect_ratio"] = serde_json::json!(r);
        } else if let Some(size) = body.get("size").and_then(|v| v.as_str()) {
            if let Some(ar) = size_to_ratio(size) {
                result["aspect_ratio"] = serde_json::json!(ar);
            }
        }
    }

    // 3. OpenAI watermark → aigc_watermark（官方字段优先）
    if result.get("aigc_watermark").is_none() {
        if let Some(wm) = body.get("watermark") {
            result["aigc_watermark"] = wm.clone();
        }
    }

    // 4. response_format: OpenAI b64_json → MiniMax base64
    if result
        .get("response_format")
        .and_then(|v| v.as_str())
        .is_some_and(|rf| rf == "b64_json")
    {
        result["response_format"] = serde_json::json!("base64");
    }

    // 5. OpenAI image/image_urls → subject_reference（官方 subject_reference 优先）
    if result.get("subject_reference").is_none() {
        let urls = collect_image_urls(body, &["image", "image_urls", "image[]"]);
        if !urls.is_empty() {
            let refs: Vec<serde_json::Value> = urls
                .into_iter()
                .map(|u| {
                    serde_json::json!({
                        "type": "character",
                        "image_file": u
                    })
                })
                .collect();
            result["subject_reference"] = serde_json::Value::Array(refs);
        }
    }

    result
}

// ── Gemini 图片格式转换工具 ─────────────────────────────────────

/// 解析 data URI 为 Gemini inline_data 格式 {mime_type, data}。
/// 支持 `data:image/png;base64,xxxx` 和纯 base64 字符串（默认 image/png）。
fn parse_data_uri_to_inline_data(input: &str) -> Option<serde_json::Value> {
    let input = input.trim();
    if let Some(rest) = input.strip_prefix("data:") {
        let (meta, data) = rest.split_once(',')?;
        let mime = meta
            .split(';')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("image/png");
        Some(serde_json::json!({ "mime_type": mime, "data": data }))
    } else if is_b64(input, 101) {
        Some(serde_json::json!({ "mime_type": "image/png", "data": input }))
    } else {
        None
    }
}

/// 异步下载 HTTP 图片并转为 格式（base64）。
/// 最多尝试 2 次（含首次请求），避免网络抖动导致多图场景丢图。
async fn download_image_to_base64(
    client: &reqwest::Client,
    url: &str,
) -> Option<serde_json::Value> {
    for attempt in 0..2 {
        let resp = match crate::services::http_client::with_download_timeout(client.get(url))
            .send()
            .await
        {
            Ok(r) if r.status().is_success() => r,
            Ok(r) => {
                tracing::warn!(
                    "[DownloadImage] HTTP状态码={} URL={} (重试第{}次)",
                    r.status(),
                    url,
                    attempt + 1
                );
                continue;
            }
            Err(e) => {
                tracing::warn!(
                    "[DownloadImage] 请求失败 URL={} (重试第{}次): {}",
                    url,
                    attempt + 1,
                    e
                );
                continue;
            }
        };
        let content_type = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("image/png")
            .to_string();
        let mime = content_type.split(';').next().unwrap_or("image/png").trim();
        match resp.bytes().await {
            Ok(bytes) => {
                use base64::Engine;
                let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                return Some(serde_json::json!({
                    "mime_type": mime,
                    "data": b64
                }));
            }
            Err(e) => {
                tracing::warn!(
                    "[DownloadImage] 读取响应体失败 URL={} (重试第{}次): {}",
                    url,
                    attempt + 1,
                    e
                );
                continue;
            }
        }
    }
    tracing::error!("[DownloadImage] 所有重试均已失败 URL={}", url);
    None
}

/// 批量解析图片 URL 转 base64 data，支持 HTTP URL 和 data URI。
/// HTTP URL 并发下载且自动去重（相同 URL 只下载一次），data URI 同步解析。
/// 返回与输入等长的 Vec，每个位置对应原始 URL 的解析结果。
async fn resolve_image_urls(
    client: Option<&reqwest::Client>,
    urls: &[String],
) -> Vec<Option<serde_json::Value>> {
    use std::collections::HashMap;
    let mut results: Vec<Option<serde_json::Value>> = vec![None; urls.len()];
    let mut http_tasks: Vec<(usize, String)> = Vec::new();
    // data URI / 长纯 base64 同步解析；http 并发下载（min=101 = 历史 len>100）
    for (i, url) in urls.iter().enumerate() {
        let url = url.trim();
        if is_b64(url, 101) {
            results[i] = parse_data_uri_to_inline_data(url);
        } else if url.starts_with("http") {
            http_tasks.push((i, url.to_string()));
        }
    }
    // HTTP URL 去重后并发下载
    if let Some(client) = client {
        if !http_tasks.is_empty() {
            let mut unique: Vec<String> = Vec::new();
            let mut url_idx: HashMap<String, usize> = HashMap::new();
            for (_, url) in &http_tasks {
                url_idx.entry(url.clone()).or_insert_with(|| {
                    unique.push(url.clone());
                    unique.len() - 1
                });
            }
            let dl = futures::future::join_all(
                unique.iter().map(|u| download_image_to_base64(client, u)),
            )
            .await;
            for (i, url) in http_tasks {
                results[i] = dl[url_idx[&url]].clone();
            }
        }
    }
    results
}

// ── 辅助函数 ──────────────────────────────────────────────────

/// 是否 base64：`data:`，或非 `http` 且 len≥min（1=即梦/腾讯，101=谷歌/GPT 原 len>100）
fn is_b64(s: &str, min: usize) -> bool {
    let s = s.trim();
    !s.is_empty() && (s.starts_with("data:") || (!s.starts_with("http") && s.len() >= min))
}

/// 去 `data:...,` 前缀得纯 base64；非 data URI 原样。各模块解码共用。
pub(crate) fn b64_data(s: &str) -> &str {
    let s = s.trim();
    if s.starts_with("data:") {
        s.find(',').map(|i| &s[i + 1..]).unwrap_or(s)
    } else {
        s
    }
}

/// 腾讯 FileInfos 一项；extra 如 Usage/Category。
fn tc_file(media: &str, extra: &[(&str, serde_json::Value)]) -> serde_json::Value {
    let mut v = if is_b64(media, 1) {
        serde_json::json!({ "Type": "Base64", "Base64": b64_data(media) })
    } else {
        serde_json::json!({ "Type": "Url", "Url": media.trim() })
    };
    if let Some(obj) = v.as_object_mut() {
        for (k, val) in extra {
            obj.insert((*k).into(), val.clone());
        }
    }
    v
}

/// 从请求体中按字段优先级收集媒体对象数组（保留 role 等原始元数据）。
/// 每个字段兼容：字符串、纯字符串数组、对象数组。
/// 如果是字符串形式，会自动包装成包含该字符串的单个 JSON 串元素数组。
fn collect_media_values(body: &serde_json::Value, fields: &[&str]) -> Vec<serde_json::Value> {
    for field in fields {
        if let Some(val) = body.get(*field) {
            let mut list = Vec::new();
            if val.is_string() {
                list.push(val.clone());
            } else if let Some(arr) = val.as_array() {
                list.extend(arr.iter().cloned());
            }
            if !list.is_empty() {
                return list;
            }
        }
    }
    Vec::new()
}

/// 从请求体中按字段优先级收集图片/视频 URL（提取为纯 String 列表）。
/// 每个字段兼容字符串、纯字符串数组、{url: "..."} 对象数组三种格式。
/// 默认字段优先级: image → image_urls（图片模型通用），调用方可自定义。
fn collect_image_urls(body: &serde_json::Value, fields: &[&str]) -> Vec<String> {
    let elements = collect_media_values(body, fields);
    let mut urls = Vec::new();
    for item in elements {
        if let Some(s) = item.as_str().filter(|s| !s.is_empty()) {
            urls.push(s.to_string());
        } else if let Some(u) = item
            .get("image")
            .or_else(|| item.get("image_url"))
            .or_else(|| item.get("video_url"))
            .or_else(|| item.get("url"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            urls.push(u.to_string());
        }
    }
    urls
}

/// 从数组元素中提取 (url, role/type)。
/// 兼容三种输入格式：
///   - 纯字符串 `"https://..."` → 使用 default_role
///   - 对象 `{"url": "https://...", "role": "first_frame"}` → 优先 role
///   - 对象 `{"url": "https://...", "type": "first_frame"}` → type 回退
fn parse_media_item<'a>(
    item: &'a serde_json::Value,
    default_role: &'a str,
) -> (Option<&'a str>, &'a str) {
    match item {
        serde_json::Value::String(s) => (Some(s.as_str()), default_role),
        serde_json::Value::Object(obj) => {
            let url = obj
                .get("image")
                .or_else(|| obj.get("image_url"))
                .or_else(|| obj.get("video_url"))
                .or_else(|| obj.get("url"))
                .and_then(|v| v.as_str());
            let role = obj
                .get("role")
                .or_else(|| obj.get("type"))
                .and_then(|v| v.as_str())
                .unwrap_or(default_role);
            (url, role)
        }
        _ => (None, default_role),
    }
}

/// 根据 images 数组长度推断默认 role 列表：
///   1 张 → ["first_frame"]
///   2 张 → ["first_frame", "last_frame"]（首尾帧）
///   3+ 张 → 全部 "reference_image"（多模态参考）
fn infer_image_default_roles(count: usize) -> Vec<&'static str> {
    match count {
        1 => vec!["first_frame"],
        2 => vec!["first_frame", "last_frame"],
        _ => vec!["reference_image"; count],
    }
}

/// 火山方舟多模态视频生成 role 修正。
/// 当 content 数组中同时包含 video_url 或 audio_url（参考媒体）时，
/// 火山 API 明确禁止 first_frame / last_frame 与参考媒体混用，
/// 所有 image_url 的 role 必须统一为 reference_image。
/// 此函数会：
///   1. 为缺失 role 的 image_url 补充 role = "reference_image"
///   2. 将错误的 first_frame / last_frame 纠正为 reference_image
fn ensure_image_roles_for_multimodal(content: serde_json::Value) -> serde_json::Value {
    let arr = match content.as_array() {
        Some(a) => a,
        None => return content,
    };

    // 检测是否包含 video/audio 参考媒体
    let has_video_or_audio = arr.iter().any(|item| {
        let t = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
        t == "video_url" || t == "audio_url"
    });
    if !has_video_or_audio {
        return content;
    }

    // 收集需要修正 role 的 image_url 索引：
    // - 缺失 role
    // - role 为 first_frame / last_frame（与参考媒体冲突）
    let fix_indices: Vec<usize> = arr
        .iter()
        .enumerate()
        .filter(|(_, item)| {
            if item.get("type").and_then(|v| v.as_str()) != Some("image_url") {
                return false;
            }
            // 在有多模态视频/音频参考的场景下，图片只能作为 reference_image
            // 无论它原本是不是 first_frame / last_frame，都必须强制覆盖
            true
        })
        .map(|(i, _)| i)
        .collect();

    if fix_indices.is_empty() {
        return content;
    }

    let mut patched = arr.clone();
    for &idx in &fix_indices {
        patched[idx]["role"] = serde_json::json!("reference_image");
    }

    serde_json::json!(patched)
}

// ── 通用密钥脱敏 ──────────────────────────────────────────────

/// 对字符串中的 API 密钥进行脱敏处理
pub fn mask_key_in_string(text: &str, api_key: &str) -> String {
    if api_key.is_empty() || !text.contains(api_key) {
        return text.to_string();
    }
    let masked = {
        let cc = api_key.chars().count();
        if cc > 8 {
            let p: String = api_key.chars().take(4).collect();
            let s: String = api_key.chars().skip(cc - 4).collect();
            format!("{}******{}", p, s)
        } else {
            "******".to_string()
        }
    };
    text.replace(api_key, &masked)
}

// ── 可灵 AI 请求体构建器 ──────────────────────────────────────
//
// 将 OpenAI 兼容格式转换为可灵官方 API 格式。
// - model → model_name（可灵官方字段名）
// - 白名单驱动参数透传，扩展时追加一行即可
// - 直通模式：body 已含 model_name → 原样透传，仅补充默认值
// 参考文档：https://klingai.com/document-api/apiReference

/// 可灵视频接口透传参数白名单
const KLING_VIDEO_PASSTHROUGH_KEYS: &[&str] = &[
    "model_name",
    "prompt",
    "negative_prompt",
    "duration",
    "mode",
    "sound",
    "aspect_ratio",
    "image",
    "image_tail",
    "image_list",
    "video_list",
    "type",
    "multi_shot",
    "multi_prompt",
    "callback_url",
    "external_task_id",
    "cfg_scale",
    "camera_control",
    "shot_type",
    "element_list",
    "voice_list",
];

/// 可灵图片接口透传参数白名单
const KLING_IMAGE_PASSTHROUGH_KEYS: &[&str] = &[
    "model_name",
    "prompt",
    "negative_prompt",
    "n",
    "aspect_ratio",
    "resolution",
    "image",
    "image_list",
    "element_list",
    "subject_image_list",
    "image_fidelity",
    "series_amount",
    "callback_url",
    "external_task_id",
    "image_reference",
    "result_type",
    "watermark_info",
];

fn is_kling_first_frame(role: &str) -> bool {
    role == "first_frame" || role == "first"
}

fn is_kling_end_frame(role: &str) -> bool {
    role == "last_frame" || role == "end_frame" || role == "last" || role == "tail"
}

fn build_kling_body(
    model: &str,
    body: &serde_json::Value,
    category: &str,
    upstream_path: &str,
) -> serde_json::Value {
    let is_omni = upstream_path.contains("omni-video") || upstream_path.contains("omni-image");
    let keys = if category == "图片" {
        &KLING_IMAGE_PASSTHROUGH_KEYS[..]
    } else {
        &KLING_VIDEO_PASSTHROUGH_KEYS[..]
    };

    let mut result = serde_json::Map::new();

    // model_name：优先使用请求体中已有的（官方原生调用），否则从 model 转换
    if let Some(mn) = body.get("model_name").and_then(|v| v.as_str()) {
        result.insert("model_name".to_string(), serde_json::json!(mn));
    } else {
        result.insert("model_name".to_string(), serde_json::json!(model));
    }

    // 白名单驱动透传（跳过 model_name，已处理）
    for &key in keys {
        if key == "model_name" {
            continue;
        }
        if let Some(val) = body.get(key) {
            result.insert(key.to_string(), val.clone());
        }
    }

    // 视频声音优先级：generate_audio（布尔）> sound（字符串）
    // generate_audio 是 OpenAI 兼容扩展参数，可灵官方使用 sound 字段
    if category == "视频" {
        if let Some(ga) = body.get("generate_audio") {
            let enabled = ga.as_bool().unwrap_or(false) || ga.as_str() == Some("true");
            result.insert(
                "sound".to_string(),
                serde_json::json!(if enabled { "on" } else { "off" }),
            );
        }
    }

    // 兼容 OpenAI 的 ratio -> aspect_ratio (可灵官方参数名为 aspect_ratio)
    if !result.contains_key("aspect_ratio") {
        if let Some(ratio) = body.get("ratio") {
            result.insert("aspect_ratio".to_string(), ratio.clone());
        }
    }

    // 视频 mode 默认从 resolution 映射（OpenAI 兼容：720p/480p->std，1080p->pro，4k->4k），未提供时兜底 std
    if category != "图片" && !result.contains_key("mode") {
        let mode_val = if let Some(res_str) = body.get("resolution").and_then(|v| v.as_str()) {
            let res_lower = res_str.to_ascii_lowercase();
            if res_lower == "1080p" {
                "pro"
            } else if res_lower == "4k" {
                "4k"
            } else {
                "std" // "720p", "480p" 映射为 std
            }
        } else {
            "std"
        };
        result.insert("mode".to_string(), serde_json::json!(mode_val));
    }

    // 视频：OpenAI 兼容 images / image_urls 数组 → 可灵官方 image / image_tail / image_list
    // 仅在未使用官方参数时生效，避免覆盖原生调用
    // omni-video：多图统一走 image_list[].image_url
    // 非 omni：含 role=reference_image → image_list[].image（多图参考），否则按数量分发首尾帧
    if category != "图片"
        && !result.contains_key("image")
        && !result.contains_key("image_tail")
        && !result.contains_key("image_list")
    {
        let images = collect_media_values(body, &["images", "image_urls"]);
        if !images.is_empty() {
            // 统一解析媒体数据并过滤空值，兼容 role 和 type
            let parsed_items: Vec<(String, String)> = images
                .iter()
                .filter_map(|item| {
                    let (url_opt, role) = parse_media_item(item, "");
                    url_opt
                        .filter(|u| !u.is_empty())
                        .map(|u| (u.to_string(), role.to_string()))
                })
                .collect();

            if !parsed_items.is_empty() {
                if is_omni {
                    // omni-video：全部走 image_list[].image_url
                    let is_len_two = parsed_items.len() == 2;
                    let is_simple_mode =
                        is_len_two && parsed_items.iter().all(|(_, role)| role.is_empty());

                    let list: Vec<serde_json::Value> = parsed_items
                        .into_iter()
                        .enumerate()
                        .map(|(idx, (url, role))| {
                            let mut obj = serde_json::Map::new();
                            obj.insert("image_url".to_string(), serde_json::json!(url));
                            if is_simple_mode {
                                if idx == 0 {
                                    obj.insert(
                                        "type".to_string(),
                                        serde_json::json!("first_frame"),
                                    );
                                } else {
                                    obj.insert("type".to_string(), serde_json::json!("end_frame"));
                                }
                            } else {
                                if is_kling_first_frame(&role) {
                                    obj.insert(
                                        "type".to_string(),
                                        serde_json::json!("first_frame"),
                                    );
                                } else if is_kling_end_frame(&role) {
                                    obj.insert("type".to_string(), serde_json::json!("end_frame"));
                                }
                            }
                            serde_json::Value::Object(obj)
                        })
                        .collect();

                    result.insert("image_list".to_string(), serde_json::Value::Array(list));
                } else {
                    // 非 omni：含 role=reference_image 或图片数大于 2 → 全部走 image_list[].image（多图参考）
                    // 否则 → 按数量分配到 image / image_tail 首尾帧
                    let has_ref_role = parsed_items
                        .iter()
                        .any(|(_, role)| role == "reference_image");

                    if has_ref_role || parsed_items.len() > 2 {
                        let list: Vec<serde_json::Value> = parsed_items
                            .iter()
                            .map(|(u, _)| serde_json::json!({ "image": u }))
                            .collect();
                        result.insert("image_list".to_string(), serde_json::Value::Array(list));
                    } else {
                        let mut first_img: Option<String> = None;
                        let mut tail_img: Option<String> = None;

                        // 1. 根据显式指定的 role / type 进行归类
                        for (url, role) in &parsed_items {
                            if is_kling_first_frame(role) {
                                first_img = Some(url.clone());
                            } else if is_kling_end_frame(role) {
                                tail_img = Some(url.clone());
                            }
                        }

                        // 2. 兜底填充（若未指定，首张为首帧，第二张为尾帧）
                        if first_img.is_none() && tail_img.is_none() {
                            first_img = Some(parsed_items[0].0.clone());
                            if parsed_items.len() >= 2 {
                                tail_img = Some(parsed_items[1].0.clone());
                            }
                        } else {
                            // 填充空缺位置
                            for (url, role) in &parsed_items {
                                if !is_kling_first_frame(role) && !is_kling_end_frame(role) {
                                    if first_img.is_none() {
                                        first_img = Some(url.clone());
                                    } else if tail_img.is_none() {
                                        tail_img = Some(url.clone());
                                    }
                                }
                            }
                        }

                        if let Some(fi) = first_img {
                            result.insert("image".to_string(), serde_json::json!(fi));
                        }
                        if let Some(ti) = tail_img {
                            result.insert("image_tail".to_string(), serde_json::json!(ti));
                        }
                    }
                }
            }
        }
    }

    // 视频：OpenAI 兼容 videos / video_urls 数组 → 可灵官方 video_list
    // 仅在未使用官方参数时生效，避免覆盖原生调用
    if category != "图片" && !result.contains_key("video_list") && is_omni {
        let videos = collect_media_values(body, &["videos"]);
        if !videos.is_empty() {
            let parsed_items: Vec<(String, String)> = videos
                .iter()
                .filter_map(|item| {
                    let (url_opt, role) = parse_media_item(item, "");
                    url_opt
                        .filter(|u| !u.is_empty())
                        .map(|u| (u.to_string(), role.to_string()))
                })
                .collect();

            if !parsed_items.is_empty() {
                // omni-video：使用 video_list 且结构包含 video_url
                let list: Vec<serde_json::Value> = parsed_items
                    .into_iter()
                    .map(|(url, role)| {
                        let mut obj = serde_json::Map::new();
                        obj.insert("video_url".to_string(), serde_json::json!(url));
                        if !role.is_empty() {
                            obj.insert("refer_type".to_string(), serde_json::json!(role));
                        } else {
                            obj.insert("refer_type".to_string(), serde_json::json!("base"));
                        }
                        serde_json::Value::Object(obj)
                    })
                    .collect();

                result.insert("video_list".to_string(), serde_json::Value::Array(list));
            }
        }
    }

    // 图片 resolution：优先可灵官方 resolution → OpenAI size → 兜底 1k
    if category == "图片" && !result.contains_key("resolution") {
        let fallback = body.get("size").and_then(|v| v.as_str()).unwrap_or("1k");
        result.insert("resolution".to_string(), serde_json::json!(fallback));
    }

    // 图片 aspect_ratio：优先可灵官方 aspect_ratio → OpenAI ratio
    if category == "图片" && !result.contains_key("aspect_ratio") {
        if let Some(ratio) = body.get("ratio").and_then(|v| v.as_str()) {
            result.insert("aspect_ratio".to_string(), serde_json::json!(ratio));
        }
    }

    // OpenAI 兼容：collect_image_urls 统一收集 image/image_urls
    // omni-image：多图 → image_list[].image
    // 非 omni：单图 → image，多图 → subject_image_list[].subject_image
    if category == "图片"
        && !result.contains_key("subject_image_list")
        && !result.contains_key("image_list")
    {
        let urls = collect_image_urls(body, &["image", "image_urls"]);
        result.remove("image");
        result.remove("image_urls");
        if is_omni {
            // omni-image：全部走 image_list[].image
            match urls.len() {
                0 => {}
                _ => {
                    let list: Vec<serde_json::Value> = urls
                        .iter()
                        .map(|u| serde_json::json!({ "image": u }))
                        .collect();
                    result.insert("image_list".to_string(), serde_json::json!(list));
                }
            }
        } else {
            // 非 omni：单图 → image，多图 → subject_image_list[].subject_image
            match urls.len() {
                0 => {}
                1 => {
                    result.insert("image".to_string(), serde_json::json!(&urls[0]));
                }
                _ => {
                    let list: Vec<serde_json::Value> = urls
                        .iter()
                        .map(|u| serde_json::json!({ "subject_image": u }))
                        .collect();
                    result.insert("subject_image_list".to_string(), serde_json::json!(list));
                }
            }
        }
    }

    serde_json::Value::Object(result)
}

fn kling_v3_content_item(type_name: &str, url: &str) -> serde_json::Value {
    serde_json::json!({ "type": type_name, "url": url })
}

fn kling_v3_image_type(role: &str, idx: usize, pair_plain: bool) -> &'static str {
    if pair_plain {
        return if idx == 0 {
            "first_frame"
        } else {
            "last_frame"
        };
    }
    match role.to_ascii_lowercase().as_str() {
        "first_frame" | "first" => "first_frame",
        "last_frame" | "end_frame" | "last" | "tail" => "last_frame",
        "refer_image" | "reference_image" => "refer_image",
        _ if idx == 0 => "first_frame",
        _ => "refer_image",
    }
}

fn kling_v3_build_settings(body: &serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
    let mut settings = serde_json::Map::new();
    let resolution = body
        .pointer("/settings/resolution")
        .or_else(|| body.get("resolution"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "720p".into());
    settings.insert("resolution".into(), serde_json::json!(resolution));
    if let Some(d) = body
        .pointer("/settings/duration")
        .or_else(|| body.get("duration"))
    {
        settings.insert("duration".into(), d.clone());
    }
    // settings.audio / audio / OpenAI generate_audio → off|native
    let audio = if let Some(a) = body
        .pointer("/settings/audio")
        .or_else(|| body.get("audio"))
        .and_then(|v| v.as_str())
    {
        match a.to_ascii_lowercase().as_str() {
            "off" | "false" => "off",
            _ => "native",
        }
    } else if let Some(ga) = body.get("generate_audio") {
        let on = ga.as_bool().unwrap_or(false) || ga.as_str() == Some("true");
        if on {
            "native"
        } else {
            "off"
        }
    } else {
        "off"
    };
    settings.insert("audio".into(), serde_json::json!(audio));
    if let Some(r) = body
        .pointer("/settings/aspect_ratio")
        .or_else(|| body.get("aspect_ratio"))
        .or_else(|| body.get("ratio"))
    {
        settings.insert("aspect_ratio".into(), r.clone());
    }
    if let Some(ms) = body
        .pointer("/settings/multi_shot")
        .or_else(|| body.get("multi_shot"))
    {
        settings.insert("multi_shot".into(), ms.clone());
    }
    settings
}

fn kling_v3_build_options(body: &serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
    let mut options = body
        .get("options")
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    for key in ["callback_url", "external_task_id", "watermark_info"] {
        if !options.contains_key(key) {
            if let Some(v) = body.get(key) {
                options.insert(key.into(), v.clone());
            }
        }
    }
    options
}

/// 可灵 3.0：contents / settings / options（模型在 URL）
/// - 文生：顶层 `prompt`，无 contents
/// - 图生 / Omni：`contents`（含 prompt 条目 + 媒体；Omni 的 prompt 一律在 contents）
fn build_kling_v3_body(body: &serde_json::Value, upstream_path: &str) -> serde_json::Value {
    let is_omni = upstream_path.contains("omni-video");

    // 已含 contents 透传；文生 prompt+settings 也可透传。Omni 禁止仅靠顶层 prompt 透传。
    if body.get("contents").is_some()
        || (!is_omni && body.get("prompt").is_some() && body.get("settings").is_some())
    {
        let mut out = body.clone();
        if let Some(obj) = out.as_object_mut() {
            obj.remove("model");
            obj.remove("model_name");
            // Omni：顶层 prompt 迁入 contents（已有 prompt 条目则只去掉顶层）
            if is_omni {
                if let Some(p) = obj.remove("prompt") {
                    let text = p.as_str().unwrap_or("").trim();
                    if !text.is_empty() {
                        let mut contents = obj
                            .remove("contents")
                            .and_then(|v| v.as_array().cloned())
                            .unwrap_or_default();
                        let has_prompt = contents
                            .iter()
                            .any(|c| c.get("type").and_then(|t| t.as_str()) == Some("prompt"));
                        if !has_prompt {
                            contents
                                .insert(0, serde_json::json!({ "type": "prompt", "text": text }));
                        }
                        obj.insert("contents".into(), serde_json::Value::Array(contents));
                    }
                }
            }
            let mut settings = obj
                .remove("settings")
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            for (k, v) in kling_v3_build_settings(body) {
                settings.entry(k).or_insert(v);
            }
            obj.insert("settings".into(), serde_json::Value::Object(settings));
            let options = kling_v3_build_options(body);
            if !options.is_empty() {
                obj.insert("options".into(), serde_json::Value::Object(options));
            }
        }
        return out;
    }

    // 媒体 → contents（prompt 稍后按文/非文分流）；仅新协议 images/image_urls/videos，不读旧 image/image_tail
    let mut media: Vec<serde_json::Value> = Vec::new();

    let images = collect_media_values(body, &["images", "image_urls"]);
    let parsed_imgs: Vec<(String, String)> = images
        .iter()
        .filter_map(|item| {
            let (url_opt, role) = parse_media_item(item, "");
            url_opt
                .filter(|u| !u.is_empty())
                .map(|u| (u.to_string(), role.to_string()))
        })
        .collect();
    let pair_plain = parsed_imgs.len() == 2 && parsed_imgs.iter().all(|(_, r)| r.is_empty());
    for (idx, (url, role)) in parsed_imgs.into_iter().enumerate() {
        media.push(kling_v3_content_item(
            kling_v3_image_type(&role, idx, pair_plain),
            &url,
        ));
    }

    if is_omni || body.get("videos").is_some() {
        for item in collect_media_values(body, &["videos"]) {
            let (url_opt, role) = parse_media_item(&item, "");
            let Some(url) = url_opt.filter(|u| !u.is_empty()) else {
                continue;
            };
            let ty = match role.to_ascii_lowercase().as_str() {
                "feature" | "feature_video" => "feature_video",
                _ => "base_video",
            };
            media.push(kling_v3_content_item(ty, url));
        }
    }

    // 文生：顶层 prompt；图生 / Omni：prompt 进 contents
    let is_text = !is_omni && media.is_empty();
    let mut result = serde_json::Map::new();

    if is_text {
        if let Some(p) = body.get("prompt") {
            result.insert("prompt".into(), p.clone());
        }
    } else {
        let mut contents = Vec::with_capacity(media.len() + 1);
        if let Some(p) = body
            .get("prompt")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            contents.push(serde_json::json!({ "type": "prompt", "text": p }));
        }
        contents.extend(media);
        result.insert("contents".into(), serde_json::Value::Array(contents));
    }

    result.insert(
        "settings".into(),
        serde_json::Value::Object(kling_v3_build_settings(body)),
    );
    let options = kling_v3_build_options(body);
    if !options.is_empty() {
        result.insert("options".into(), serde_json::Value::Object(options));
    }

    serde_json::Value::Object(result)
}

// ── 可灵 JWT 自动生成（仅旧 target_type=kling）────────────────
//
// 渠道 api_key 格式："{access_key}:{secret_key}"
// 使用 HS256 算法生成 30 分钟有效期的 JWT Token。
// 如果 api_key 不含 ":" 分隔符，视为已生成的 Token / 普通 Bearer，由调用方直传。
// 新标准 kling_video 使用官方 API Key + Authorization: Bearer，不走本函数。

fn generate_kling_jwt(api_key: &str) -> Option<String> {
    // 不含 ":" 时视为已生成的 JWT 或普通 Bearer Token，直接使用
    let (ak, sk) = api_key.split_once(':')?;
    if ak.is_empty() || sk.is_empty() {
        return None;
    }

    let now = chrono::Utc::now().timestamp() as usize;
    let claims = serde_json::json!({
        "iss": ak,
        "exp": now + 1800,
        "nbf": now - 5
    });

    let header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256);
    let key = jsonwebtoken::EncodingKey::from_secret(sk.as_bytes());

    jsonwebtoken::encode(&header, &claims, &key).ok()
}

// ── 腾讯云 VOD AIGC 签名及请求体构建 ─────────────────────────
//
// 密钥格式：{SecretId}:{SecretKey}:{SubAppId}
// 模型格式：{ModelName}@{ModelVersion}

use hmac::Mac;
use sha2::{Digest, Sha256};

/// TC3-HMAC-SHA256 签名生成器，必须在完整 body 序列化后调用
pub fn build_tencent_vod_headers(
    secret_id: &str,
    secret_key: &str,
    action: &str,
    body: &str,
) -> Vec<(reqwest::header::HeaderName, reqwest::header::HeaderValue)> {
    let service = "vod";
    let host = "vod.tencentcloudapi.com";
    let timestamp = chrono::Utc::now().timestamp();
    let date = chrono::Utc::now().format("%Y-%m-%d").to_string();

    // CanonicalRequest
    let hashed_payload = format!("{:x}", Sha256::digest(body.as_bytes()));
    let canonical_request = format!(
        "POST\n/\n\ncontent-type:application/json\nhost:{}\n\ncontent-type;host\n{}",
        host, hashed_payload
    );

    // StringToSign
    let credential_scope = format!("{}/{}/tc3_request", date, service);
    let hashed_canonical = format!("{:x}", Sha256::digest(canonical_request.as_bytes()));
    let string_to_sign = format!(
        "TC3-HMAC-SHA256\n{}\n{}\n{}",
        timestamp, credential_scope, hashed_canonical
    );

    // Signature
    let secret_date = hmac_sha256(format!("TC3{}", secret_key).as_bytes(), date.as_bytes());
    let secret_service = hmac_sha256(&secret_date, service.as_bytes());
    let secret_signing = hmac_sha256(&secret_service, b"tc3_request");
    let signature = hex::encode(hmac_sha256(&secret_signing, string_to_sign.as_bytes()));

    let authorization = format!(
        "TC3-HMAC-SHA256 Credential={}/{}, SignedHeaders=content-type;host, Signature={}",
        secret_id, credential_scope, signature
    );

    vec![
        (
            reqwest::header::CONTENT_TYPE,
            reqwest::header::HeaderValue::from_static("application/json"),
        ),
        (
            reqwest::header::HeaderName::from_static("x-tc-action"),
            reqwest::header::HeaderValue::from_str(action).unwrap(),
        ),
        (
            reqwest::header::HeaderName::from_static("x-tc-version"),
            reqwest::header::HeaderValue::from_static("2018-07-17"),
        ),
        (
            reqwest::header::HeaderName::from_static("x-tc-timestamp"),
            reqwest::header::HeaderValue::from_str(&timestamp.to_string()).unwrap(),
        ),
        (
            reqwest::header::AUTHORIZATION,
            reqwest::header::HeaderValue::from_str(&authorization).unwrap(),
        ),
    ]
}

fn hmac_sha256(key: &[u8], msg: &[u8]) -> Vec<u8> {
    let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(key).expect("HMAC key");
    mac.update(msg);
    mac.finalize().into_bytes().to_vec()
}

/// 解析三段式密钥 SecretId:SecretKey:SubAppId
pub fn parse_tencent_vod_key(api_key: &str) -> (&str, &str, u64) {
    let parts: Vec<&str> = api_key.splitn(3, ':').collect();
    if parts.len() >= 3 {
        (parts[0], parts[1], parts[2].parse().unwrap_or(0))
    } else {
        ("", "", 0)
    }
}

/// 拆分 ModelName@ModelVersion
fn split_model(model_str: &str) -> (&str, &str) {
    model_str.split_once('@').unwrap_or((model_str, ""))
}

/// settings.key，否则顶层 key（兼容可灵官方 settings）
fn tc_setting<'a>(body: &'a serde_json::Value, key: &str) -> Option<&'a serde_json::Value> {
    body.get("settings")
        .and_then(|s| s.get(key))
        .or_else(|| body.get(key))
}

fn tc_prompt_str(v: Option<&serde_json::Value>) -> Option<&str> {
    v.and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn tc_enabled_flag(v: &serde_json::Value) -> bool {
    v.as_bool().unwrap_or(false) || v.as_str() == Some("true")
}

fn tc_en_dis(enabled: bool) -> &'static str {
    if enabled {
        "Enabled"
    } else {
        "Disabled"
    }
}

fn tc_push_unique(dst: &mut Vec<String>, url: &str) {
    if !url.is_empty() && !dst.iter().any(|e| e == url) {
        dst.push(url.to_string());
    }
}

fn tc_push_image(dst: &mut Vec<(String, &'static str)>, url: &str, role: &'static str) {
    if !url.is_empty() && !dst.iter().any(|(e, _)| e == url) {
        dst.push((url.to_string(), role));
    }
}

fn tc_list_image_role(role: &str) -> &'static str {
    match role {
        "first_frame" => "first_frame",
        "end_frame" | "last_frame" => "last_frame",
        _ => "reference_image",
    }
}

fn tc_content_media_url(item: &serde_json::Value) -> Option<&str> {
    item.get("url")
        .or_else(|| item.get("image_url"))
        .or_else(|| item.get("video_url"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
}

/// 顶层 prompt/Prompt，或 contents[{type:prompt}].text（仅取文案，不扫媒体）
fn tc_video_prompt(body: &serde_json::Value) -> Option<&str> {
    tc_prompt_str(body.get("prompt").or_else(|| body.get("Prompt"))).or_else(|| {
        body.get("contents")
            .and_then(|c| c.as_array())
            .and_then(|arr| {
                arr.iter().find_map(|item| {
                    if item.get("type").and_then(|t| t.as_str()) != Some("prompt") {
                        return None;
                    }
                    tc_prompt_str(item.get("text"))
                })
            })
    })
}

/// 视频输入源：顶层 + 列表字段 + 可灵 contents（contents 单次扫描）
fn tc_collect_video_src(
    body: &serde_json::Value,
) -> (Option<&str>, Vec<(String, &'static str)>, Vec<String>) {
    let mut prompt = tc_prompt_str(body.get("prompt").or_else(|| body.get("Prompt")));
    let mut images: Vec<(String, &'static str)> = Vec::new();
    let mut videos: Vec<String> = Vec::new();

    for field in ["video_url", "videos", "video_list"] {
        for u in collect_image_urls(body, &[field]) {
            tc_push_unique(&mut videos, &u);
        }
    }
    if let Some(u) = body
        .get("image")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        tc_push_image(&mut images, u, "first_frame");
    }
    if let Some(u) = body
        .get("image_tail")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        tc_push_image(&mut images, u, "last_frame");
    }
    // 与方舟等一致：未标 role 时按数量推断（1→首帧，2→首尾，3+→参考）
    let list_images = collect_media_values(body, &["image_list", "images", "image_urls"]);
    if !list_images.is_empty() {
        let defaults = infer_image_default_roles(list_images.len());
        for (i, item) in list_images.iter().enumerate() {
            let (url, role) =
                parse_media_item(item, defaults.get(i).copied().unwrap_or("reference_image"));
            if let Some(u) = url.filter(|s| !s.is_empty()) {
                tc_push_image(&mut images, u, tc_list_image_role(role));
            }
        }
    }

    if let Some(arr) = body.get("contents").and_then(|v| v.as_array()) {
        for item in arr {
            match item.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                "prompt" => {
                    if prompt.is_none() {
                        prompt = tc_prompt_str(item.get("text"));
                    }
                }
                "first_frame" => {
                    if let Some(u) = tc_content_media_url(item) {
                        tc_push_image(&mut images, u, "first_frame");
                    }
                }
                "last_frame" => {
                    if let Some(u) = tc_content_media_url(item) {
                        tc_push_image(&mut images, u, "last_frame");
                    }
                }
                "refer_image" => {
                    if let Some(u) = tc_content_media_url(item) {
                        tc_push_image(&mut images, u, "reference_image");
                    }
                }
                "base_video" | "feature_video" => {
                    if let Some(u) = tc_content_media_url(item) {
                        tc_push_unique(&mut videos, u);
                    }
                }
                _ => {}
            }
        }
    }

    (prompt, images, videos)
}

fn tc_video_usage(role: &str, idx: usize, count: usize, has_video: bool) -> &'static str {
    match role {
        "first_frame" => "FirstFrame",
        "last_frame" => "LastFrame",
        "reference_image" => "Reference",
        _ if has_video || count > 2 => "Reference",
        _ if count == 2 && idx == 0 => "FirstFrame",
        _ if count == 2 => "LastFrame",
        _ => "FirstFrame",
    }
}

/// 组装 FileInfos；尾帧 URL 走 LastFrameUrl，base64 进 FileInfos
fn tc_build_video_file_infos(
    images: Vec<(String, &'static str)>,
    videos: &[String],
) -> (Vec<serde_json::Value>, Option<String>) {
    let has_video = !videos.is_empty();
    let count = images.len();
    let mut fi_arr = Vec::new();
    let mut last_frame_url = None;
    for (idx, (u, role)) in images.into_iter().enumerate() {
        let usage = tc_video_usage(role, idx, count, has_video);
        if usage == "LastFrame" {
            last_frame_url = Some(u);
        } else {
            fi_arr.push(tc_file(&u, &[("Usage", serde_json::json!(usage))]));
        }
    }
    for vu in videos {
        fi_arr.push(tc_file(
            vu,
            &[
                ("Category", serde_json::json!("Video")),
                ("Usage", serde_json::json!("Reference")),
            ],
        ));
    }
    if let Some(url) = last_frame_url.take() {
        if is_b64(&url, 1) {
            fi_arr.push(tc_file(&url, &[("Usage", serde_json::json!("LastFrame"))]));
        } else {
            last_frame_url = Some(url);
        }
    }
    (fi_arr, last_frame_url)
}

fn tc_build_video_output_config(
    body: &serde_json::Value,
) -> serde_json::Map<String, serde_json::Value> {
    let mut oc = serde_json::Map::new();
    if let Some(r) = tc_setting(body, "resolution").and_then(|v| v.as_str()) {
        oc.insert("Resolution".into(), serde_json::json!(r.to_uppercase()));
    } else if let Some(mode) = body.get("mode").and_then(|v| v.as_str()) {
        let res = match mode {
            "std" => "720P".to_string(),
            "pro" => "1080P".to_string(),
            other => other.to_uppercase(),
        };
        oc.insert("Resolution".into(), serde_json::json!(res));
    }
    if let Some(r) = tc_setting(body, "aspect_ratio")
        .or_else(|| body.get("ratio"))
        .and_then(|v| v.as_str())
    {
        oc.insert("AspectRatio".into(), serde_json::json!(r));
    }
    if let Some(d) = tc_setting(body, "duration") {
        if let Some(n) = d
            .as_f64()
            .or_else(|| d.as_str().and_then(|s| s.parse::<f64>().ok()))
        {
            oc.insert("Duration".into(), serde_json::json!(n));
        }
    }
    if let Some(op) = body.get("OffPeak").and_then(|v| v.as_str()) {
        oc.insert("OffPeak".into(), serde_json::json!(op));
    } else if body.get("service_tier").and_then(|v| v.as_str()) == Some("flex") {
        oc.insert("OffPeak".into(), serde_json::json!("Enabled"));
    }
    if let Some(wm) = body.get("watermark") {
        oc.insert(
            "LogoAdd".into(),
            serde_json::json!(tc_en_dis(tc_enabled_flag(wm))),
        );
    }
    // generate_audio > settings.audio/audio > sound
    let audio = if let Some(ga) = body.get("generate_audio") {
        Some(tc_enabled_flag(ga))
    } else if let Some(a) = tc_setting(body, "audio").and_then(|v| v.as_str()) {
        Some(!matches!(a.to_ascii_lowercase().as_str(), "off" | "false"))
    } else {
        body.get("sound")
            .and_then(|v| v.as_str())
            .map(|s| s.eq_ignore_ascii_case("on"))
    };
    if let Some(enabled) = audio {
        oc.insert(
            "AudioGeneration".into(),
            serde_json::json!(tc_en_dis(enabled)),
        );
    }
    if !oc.contains_key("Resolution") {
        oc.insert("Resolution".into(), serde_json::json!("720P"));
    }
    oc.insert("InputComplianceCheck".into(), serde_json::json!("Disabled"));
    oc.insert(
        "OutputComplianceCheck".into(),
        serde_json::json!("Disabled"),
    );
    oc
}

fn tc_apply_enhance_prompt(tb: &mut serde_json::Value, body: &serde_json::Value) {
    if let Some(v) = body.get("EnhancePrompt").and_then(|v| v.as_str()) {
        tb["EnhancePrompt"] = serde_json::json!(v);
    } else if let Some(v) = body
        .get("prompt_extend")
        .or_else(|| body.get("enhance_prompt"))
    {
        let enabled = tc_enabled_flag(v)
            || v.as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("enabled"));
        tb["EnhancePrompt"] = serde_json::json!(tc_en_dis(enabled));
    }
}

// ── 图片请求体构建 ──────────────────────────────────────
// OpenAI snake_case → 腾讯云 PascalCase
// AigcImageOutputConfig：Resolution / AspectRatio / OutputImageCount / OutputFormat / LogoAdd

pub fn build_tencent_vod_image_body(
    model_str: &str,
    body: &serde_json::Value,
) -> serde_json::Value {
    let (model_name, model_version) = split_model(model_str);
    let mut tb = serde_json::json!({ "ModelName": model_name });
    if !model_version.is_empty() {
        tb["ModelVersion"] = serde_json::json!(model_version);
    }

    // Prompt / NegativePrompt
    if let Some(v) = body
        .get("prompt")
        .or_else(|| body.get("Prompt"))
        .and_then(|v| v.as_str())
    {
        tb["Prompt"] = serde_json::json!(v);
    }
    if let Some(v) = body
        .get("negative_prompt")
        .or_else(|| body.get("NegativePrompt"))
        .and_then(|v| v.as_str())
    {
        tb["NegativePrompt"] = serde_json::json!(v);
    }

    // FileInfos：用户已传则原样透传；否则从 images 构建（base64→Type=Base64，否则 Url）
    if let Some(fi) = body.get("FileInfos") {
        tb["FileInfos"] = fi.clone();
    } else {
        let urls = collect_image_urls(body, &["image", "image_urls", "image_list"]);
        if !urls.is_empty() {
            let fi: Vec<_> = urls.iter().map(|u| tc_file(u, &[])).collect();
            tb["FileInfos"] = serde_json::json!(fi);
        }
    }

    // OutputConfig：已有则原样透传；否则仅从 OpenAI 扁平参数构建
    if let Some(oc) = body.get("OutputConfig") {
        tb["OutputConfig"] = oc.clone();
    } else {
        let mut oc = serde_json::Map::new();
        if let Some(n) = body.get("n").and_then(|v| v.as_i64()) {
            oc.insert("OutputImageCount".into(), serde_json::json!(n));
        }
        if let Some(r) = body.get("resolution").and_then(|v| v.as_str()) {
            oc.insert("Resolution".into(), serde_json::json!(r.to_uppercase()));
        }
        if let Some(r) = body.get("ratio").and_then(|v| v.as_str()) {
            oc.insert("AspectRatio".into(), serde_json::json!(r));
        }
        if !oc.contains_key("AspectRatio") {
            if let Some(size) = body.get("size").and_then(|v| v.as_str()) {
                if let Some(ratio) = size_to_ratio(size) {
                    oc.insert("AspectRatio".into(), serde_json::json!(ratio));
                }
            }
        }
        // output_format → OutputFormat（勿用 response_format，那是投递方式）
        if let Some(f) = body.get("output_format").and_then(|v| v.as_str()) {
            oc.insert("OutputFormat".into(), serde_json::json!(f));
        }
        if let Some(wm) = body.get("watermark") {
            oc.insert(
                "LogoAdd".into(),
                serde_json::json!(tc_en_dis(tc_enabled_flag(wm))),
            );
        }
        if !oc.contains_key("Resolution") {
            oc.insert("Resolution".into(), serde_json::json!("1K"));
        }
        tb["OutputConfig"] = serde_json::Value::Object(oc);
    }

    if let Some(s) = body.get("seed").or_else(|| body.get("Seed")) {
        tb["Seed"] = s.clone();
    }
    if let Some(v) = body.get("ExtInfo") {
        tb["ExtInfo"] = v.clone();
    }
    tc_apply_enhance_prompt(&mut tb, body);
    tb
}

// ── 视频请求体构建 ──────────────────────────────────────
// AigcVideoOutputConfig：Duration / Resolution / AspectRatio
// FileInfos Usage：有视频时图片=Reference；无视频≤2张=FirstFrame/LastFrame，>2=Reference
// 可灵官方 contents/settings 经此转换为腾讯云 PascalCase

pub fn build_tencent_vod_video_body(
    model_str: &str,
    body: &serde_json::Value,
) -> serde_json::Value {
    let (model_name, model_version) = split_model(model_str);
    let mut tb = serde_json::json!({ "ModelName": model_name });
    if !model_version.is_empty() {
        tb["ModelVersion"] = serde_json::json!(model_version);
    }

    if let Some(v) = body
        .get("negative_prompt")
        .or_else(|| body.get("NegativePrompt"))
        .and_then(|v| v.as_str())
    {
        tb["NegativePrompt"] = serde_json::json!(v);
    }

    if let Some(fi) = body.get("FileInfos") {
        // 原生 FileInfos：只补 Prompt，不扫媒体
        tb["FileInfos"] = fi.clone();
        if let Some(v) = tc_video_prompt(body) {
            tb["Prompt"] = serde_json::json!(v);
        }
    } else {
        let (prompt, images, videos) = tc_collect_video_src(body);
        if let Some(v) = prompt {
            tb["Prompt"] = serde_json::json!(v);
        }
        let (fi_arr, last_frame_url) = tc_build_video_file_infos(images, &videos);
        if let Some(url) = last_frame_url {
            tb["LastFrameUrl"] = serde_json::json!(url);
        }
        if !fi_arr.is_empty() {
            tb["FileInfos"] = serde_json::json!(fi_arr);
        }
    }

    // 用户显式 LastFrameUrl 原样透传（可与 FileInfos 并存，覆盖推导结果）
    if let Some(v) = body.get("LastFrameUrl") {
        tb["LastFrameUrl"] = v.clone();
    }

    if let Some(oc) = body.get("OutputConfig") {
        tb["OutputConfig"] = oc.clone();
    } else {
        tb["OutputConfig"] = serde_json::Value::Object(tc_build_video_output_config(body));
    }

    if let Some(s) = body.get("seed").or_else(|| body.get("Seed")) {
        tb["Seed"] = s.clone();
    }
    if let Some(v) = body.get("SubjectInfo").or_else(|| body.get("subject_info")) {
        tb["SubjectInfo"] = v.clone();
    }
    if let Some(v) = body.get("ExtInfo") {
        tb["ExtInfo"] = v.clone();
    }
    tc_apply_enhance_prompt(&mut tb, body);
    tb
}

/// OpenAI `size`（`16:9` 或 `1024x1024`）→ 最近标准宽高比。
/// 供腾讯云 / MiniMax 等共用：含 `:` 直通；解析失败（如 `auto`）回退原串。
fn size_to_ratio(size: &str) -> Option<&str> {
    let s = size.trim();
    if s.is_empty() {
        return None;
    }
    if s.contains(':') {
        return Some(s);
    }
    let Some((w, h)) = s
        .split_once('x')
        .or_else(|| s.split_once('X'))
        .or_else(|| s.split_once('*'))
        .or_else(|| s.split_once('×'))
        .and_then(|(a, b)| {
            let w = a.trim().parse::<f64>().ok()?;
            let h = b.trim().parse::<f64>().ok()?;
            (w > 0.0 && h > 0.0).then_some((w, h))
        })
    else {
        return Some(s);
    };
    let r = w / h;
    const CANDIDATES: &[(&str, f64)] = &[
        ("1:1", 1.0),
        ("3:2", 1.5),
        ("4:3", 4.0 / 3.0),
        ("16:9", 16.0 / 9.0),
        ("21:9", 21.0 / 9.0),
        ("2:3", 2.0 / 3.0),
        ("3:4", 0.75),
        ("9:16", 9.0 / 16.0),
    ];
    CANDIDATES
        .iter()
        .min_by(|a, b| {
            (r - a.1)
                .abs()
                .partial_cmp(&(r - b.1).abs())
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|c| c.0)
}

// ── 即梦AI（火山引擎 CV 视觉服务）────────────────────────────

/// 解析即梦两段式密钥 AccessKeyID:SecretAccessKey
pub fn parse_jimeng_key(api_key: &str) -> (&str, &str) {
    let parts: Vec<&str> = api_key.splitn(2, ':').collect();
    if parts.len() >= 2 {
        (parts[0], parts[1])
    } else {
        ("", "")
    }
}

/// 即梦AI签名鉴权头构建（火山引擎 CV 服务 Signature V4）
/// action: "CVSync2AsyncSubmitTask" 或 "CVSync2AsyncGetResult"
/// base_url: 渠道配置的上游地址，用于动态提取 host（如 https://visual.volcengineapi.com）
/// 仅返回签名相关 header（X-Date/X-Content-Sha256/Authorization），
/// Content-Type 和 Host 由调用方或 reqwest 自动设置，避免重复 header 导致签名不匹配
pub fn build_jimeng_headers(
    access_key: &str,
    secret_key: &str,
    action: &str,
    body: &str,
    base_url: &str,
) -> Vec<(String, String)> {
    #[cfg(not(feature = "commercial_plugins"))]
    {
        let _ = access_key;
        let _ = secret_key;
        let _ = action;
        let _ = body;
        let _ = base_url;
        tracing::warn!("[JimengSign] 签名在开源版本（未装载商业插件）中未启用");
        vec![]
    }
    #[cfg(feature = "commercial_plugins")]
    {
        // 从 base_url 动态提取 host（与素材库 call_api 一致）
        // 简单字符串解析：去掉 scheme 后取到第一个 / 或结尾
        let host = base_url
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .split('/')
            .next()
            .unwrap_or("visual.volcengineapi.com");
        let query = format!("Action={}&Version=2022-08-31", action);
        let (auth, x_date, payload_hash) = crate::services::volcengine::volcengine_sign(
            access_key,
            secret_key,
            "POST",
            &host,
            "/",
            &query,
            "cv",
            "cn-north-1",
            body.as_bytes(),
        );
        // 调试日志：输出签名关键参数，便于排查 SignatureDoesNotMatch
        tracing::info!(
            "[JimengSign] 主机={} 查询参数={} AK={} 消息体长度={} 消息体哈希={} 日期={}",
            host,
            query,
            access_key,
            body.len(),
            payload_hash,
            x_date
        );
        // 仅返回签名相关 header（与素材库 call_api 一致，不设 Content-Type/Host）
        vec![
            ("X-Date".to_string(), x_date),
            ("X-Content-Sha256".to_string(), payload_hash),
            ("Authorization".to_string(), auth),
        ]
    }
}

/// 即梦图片请求体构建：OpenAI 格式 → 即梦 CV 格式
/// req_key 固定为渠道模型映射后的 model（无映射时即为渠道里选择的模型ID）
fn build_jimeng_image_body(model: &str, body: &serde_json::Value) -> serde_json::Value {
    let mut fwd = body.clone();
    // req_key = 模型标识（由渠道模型映射决定）
    fwd["req_key"] = serde_json::json!(model);
    // 清理 OpenAI 特有字段（已转换为即梦原生参数）
    if let Some(obj) = fwd.as_object_mut() {
        obj.remove("model");
    }

    // OpenAI size → 即梦 width/height（仅当用户未直接传 width/height 时）
    if fwd.get("width").is_none() && fwd.get("height").is_none() {
        if let Some(size) = body.get("size").and_then(|v| v.as_str()) {
            if let Some((w, h)) = size
                .split_once('x')
                .or_else(|| size.split_once('X'))
                .or_else(|| size.split_once('×'))
                .or_else(|| size.split_once('*'))
            {
                if let (Ok(wv), Ok(hv)) = (w.parse::<i64>(), h.parse::<i64>()) {
                    fwd["width"] = serde_json::json!(wv);
                    fwd["height"] = serde_json::json!(hv);
                }
            }
        }
    }
    if let Some(obj) = fwd.as_object_mut() {
        obj.remove("size");
    }

    // OpenAI image/image_urls → 即梦 image_urls（优先级: image > image_urls）
    if fwd.get("image_urls").is_none() {
        let images = collect_image_urls(body, &["image", "image_urls"]);
        if !images.is_empty() {
            fwd["image_urls"] = serde_json::json!(images);
        }
    }
    if let Some(obj) = fwd.as_object_mut() {
        obj.remove("image");
    }

    // 清理 OpenAI 特有字段（return_url/logo_info 在轮询阶段的 req_json 中构建）
    if let Some(obj) = fwd.as_object_mut() {
        obj.remove("response_format");
        obj.remove("watermark");
    }

    fwd
}

/// 即梦视频请求体构建：OpenAI 格式 → 即梦 CV 格式
fn build_jimeng_video_body(model: &str, body: &serde_json::Value) -> serde_json::Value {
    let mut fwd = body.clone();
    fwd["req_key"] = serde_json::json!(model);
    if let Some(obj) = fwd.as_object_mut() {
        obj.remove("model");
    }

    // OpenAI duration（秒）→ 即梦 frames（5秒=121帧, 10秒=241帧）
    if fwd.get("frames").is_none() {
        if let Some(dur) = body.get("duration").and_then(|v| v.as_f64()) {
            fwd["frames"] = serde_json::json!(if dur <= 5.0 { 121 } else { 241 });
        }
    }
    if let Some(obj) = fwd.as_object_mut() {
        obj.remove("duration");
    }

    // OpenAI ratio/aspect_ratio/size → 即梦 aspect_ratio
    if fwd.get("aspect_ratio").is_none() {
        let ratio = body
            .get("ratio")
            .and_then(|v| v.as_str())
            .or_else(|| body.get("size").and_then(|v| v.as_str()));
        if let Some(r) = ratio {
            fwd["aspect_ratio"] = serde_json::json!(r);
        }
    }
    if let Some(obj) = fwd.as_object_mut() {
        obj.remove("ratio");
        // 仅清理 size（aspect_ratio 是即梦原生参数，保留）
        obj.remove("size");
    }

    // OpenAI images/image_urls → 判断数据类型：base64 用 binary_data_base64，URL 用 image_urls
    // 优先级: images > image_urls（判断/去前缀与腾讯云 FileInfos 共用）
    if fwd.get("binary_data_base64").is_none() && fwd.get("image_urls").is_none() {
        let images = collect_image_urls(body, &["images", "image_urls"]);
        if !images.is_empty() {
            if is_b64(&images[0], 1) {
                let cleaned: Vec<&str> = images.iter().map(|s| b64_data(s)).collect();
                fwd["binary_data_base64"] = serde_json::json!(cleaned);
            } else {
                fwd["image_urls"] = serde_json::json!(images);
            }
        }
    }
    if let Some(obj) = fwd.as_object_mut() {
        obj.remove("images");
    }

    if fwd.get("frames").is_none() {
        fwd["frames"] = serde_json::json!(121);
    }

    // 清理 OpenAI 特有字段（return_url/logo_info 在轮询阶段的 req_json 中构建）
    if let Some(obj) = fwd.as_object_mut() {
        obj.remove("response_format");
        obj.remove("watermark");
    }

    fwd
}

/// Bytefor 视频请求体构建：OpenAI 格式 → Bytefor 视频生成格式
fn build_bytefor_video_body(model: &str, body: &serde_json::Value) -> serde_json::Value {
    let mut fwd = body.clone();

    // model 字段
    fwd["model"] = serde_json::json!(model);

    // duration 字段
    if let Some(dur_val) = body.get("duration") {
        if let Some(d_str) = dur_val.as_str() {
            let d_clean = d_str.to_lowercase();
            if d_clean.ends_with('s') {
                fwd["duration"] = serde_json::json!(d_clean);
            } else {
                fwd["duration"] = serde_json::json!(format!("{}s", d_clean));
            }
        } else if let Some(d_num) = dur_val.as_i64() {
            fwd["duration"] = serde_json::json!(format!("{}s", d_num));
        } else if let Some(d_f64) = dur_val.as_f64() {
            fwd["duration"] = serde_json::json!(format!("{}s", d_f64));
        }
    } else {
        fwd["duration"] = serde_json::json!("5s");
    }

    // aspectRatio 字段
    if fwd.get("aspectRatio").is_none() {
        let ratio = body
            .get("aspect_ratio")
            .and_then(|v| v.as_str())
            .or_else(|| body.get("size").and_then(|v| v.as_str()));
        if let Some(r) = ratio {
            fwd["aspectRatio"] = serde_json::json!(r);
        } else {
            fwd["aspectRatio"] = serde_json::json!("16:9");
        }
    }
    if let Some(obj) = fwd.as_object_mut() {
        obj.remove("aspect_ratio");
        obj.remove("size");
    }

    // resolution 字段
    if fwd.get("resolution").is_none() {
        let res = if let Some(q) = body.get("quality").and_then(|v| v.as_str()) {
            let q_lower = q.to_lowercase();
            if q_lower == "hd" || q_lower == "high" {
                Some("1080P".to_string())
            } else if q_lower == "standard" || q_lower == "fast" {
                Some("720P".to_string())
            } else {
                None
            }
        } else {
            None
        };
        if let Some(r) = res {
            fwd["resolution"] = serde_json::json!(r);
        } else {
            fwd["resolution"] = serde_json::json!("720P");
        }
    } else {
        if let Some(res_str) = fwd["resolution"].as_str() {
            fwd["resolution"] = serde_json::json!(res_str.to_uppercase());
        }
    }
    if let Some(obj) = fwd.as_object_mut() {
        obj.remove("quality");
    }

    // referenceMode 字段：优先取 fwd 已有值，fallback 取 body.reference_mode，统一归一化为中文
    let raw_rm = fwd
        .get("referenceMode")
        .and_then(|v| v.as_str())
        .or_else(|| body.get("reference_mode").and_then(|v| v.as_str()));
    if let Some(rm) = raw_rm {
        let final_rm = match rm {
            "all" | "全能" | "全能参考" => "全能参考",
            "subject" | "主体" | "主体参考" => "主体参考",
            other => other,
        };
        fwd["referenceMode"] = serde_json::json!(final_rm);
    }
    if let Some(obj) = fwd.as_object_mut() {
        obj.remove("reference_mode");
    }

    // images 字段 (合并图片、视频、音频 URL)
    let mut images = Vec::new();
    images.extend(collect_image_urls(body, &["images", "image_urls"]));
    images.extend(collect_image_urls(body, &["videos"]));
    images.extend(collect_image_urls(body, &["audios"]));
    if !images.is_empty() {
        fwd["images"] = serde_json::json!(images);
    }
    if let Some(obj) = fwd.as_object_mut() {
        obj.remove("image_urls");
        obj.remove("videos");
        obj.remove("audios");
    }

    // 清理 OpenAI 特有且 Bytefor 不支持的参数
    if let Some(obj) = fwd.as_object_mut() {
        obj.remove("response_format");
        obj.remove("watermark");
        obj.remove("n");
    }

    fwd
}

// ── 火山引擎 AI MediaKit 插件辅助处理 ──

/// MediaKit：共用 `/enhance-video` 端点时的 tool_version（标准/专业）。
/// 极速(vve-ft)/大模型(vve-gt)走独立路径，不经此映射；字幕擦除同理。
pub fn volc_enhance_tool_version(mid: &str) -> Option<&'static str> {
    match mid {
        "vve-sd" => Some("standard"),
        "vve-pf" => Some("professional"),
        _ => None,
    }
}

#[cfg(feature = "plugin_volcengine_enhance")]
fn build_volcengine_media_enhance_body(model: &str, body: &serde_json::Value) -> serde_json::Value {
    let mut req = serde_json::Map::new();

    // 1. video_url：待处理的输入视频直链 URL (必填参数)
    if let Some(url) = body.get("video_url").and_then(|v| v.as_str()) {
        req.insert("video_url".to_string(), serde_json::json!(url));
    }

    // 2. 模式映射：标准版 / 专业版共用端点时带 tool_version
    if let Some(tv) = volc_enhance_tool_version(model) {
        req.insert("tool_version".to_string(), serde_json::json!(tv));
    }

    // 3. 透传画质增强的其它可选参数 (scene/resolution/resolution_limit/fps 等)
    for key in &[
        "scene",
        "resolution",
        "resolution_limit",
        "fps",
        "bitrate_level",
        "callback_args",
        "callback_url",
        "client_token",
        "queue_id",
        "mode",
        "output_encode_mode",
        "erase_ratio_location",
    ] {
        if let Some(v) = body.get(*key) {
            req.insert(key.to_string(), v.clone());
        }
    }

    serde_json::Value::Object(req)
}

/// 根据模型的 mid（数据库唯一标识）重构火山引擎画质增强与字幕擦除的实际物理端点路径和轮询地址。
/// 解耦 model_id 频繁变更对网关路由的影响，始终以系统内不可变且唯一的 mid 进行路由映射绑定。
pub fn resolve_volcengine_media_enhance_path(resolved: &mut ResolvedForward, model: &str) {
    #[cfg(feature = "plugin_volcengine_enhance")]
    {
        // 核心依据数据库中必定存在的系统唯一持久 mid 标识
        let mid = resolved.mid.as_deref().unwrap_or("");
        tracing::info!(
            "[VolcEnhance] 网关路径重写解析: 真实MID='{}' 模型='{}'",
            mid,
            model
        );

        // vve-sd (标准版), vve-pf (专业版), vve-ft (快速版), vve-gt (生成式版), vvs-er (字幕擦除标准版), vvs-ep (字幕擦除专业版)
        let is_volc_enhance = matches!(
            mid,
            "vve-sd" | "vve-pf" | "vve-ft" | "vve-gt" | "vvs-er" | "vvs-ep"
        );
        if is_volc_enhance {
            let path = match mid {
                "vve-ft" => "/api/v1/tools/enhance-video-fast",
                "vve-gt" => "/api/v1/tools/enhance-video-generative",
                "vvs-ep" => "/api/v1/tools/erase-video-subtitle-pro",
                "vvs-er" => "/api/v1/tools/erase-video-subtitle",
                _ => "/api/v1/tools/enhance-video",
            };
            resolved.upstream_path = path.to_string();
            resolved.target_type = "volcengine_media_enhance".to_string();
            resolved.poll_path = Some("/api/v1/tasks/${task_id}".to_string());
        }
    }
    #[cfg(not(feature = "plugin_volcengine_enhance"))]
    {
        let _ = resolved;
        let _ = model;
    }
}

// ── 统一后处理 content_to_prompt 提取与覆盖辅助 ──

/// 对最终拼装的请求体进行 inplace 修改，当没有定义 prompt 且包含 content 时提取 content 文本字段赋值给 prompt
fn apply_content_to_prompt(result: &mut serde_json::Value) {
    if result.get("prompt").is_none() {
        if let Some(content) = result.get("content") {
            let text_opt = match content {
                serde_json::Value::String(s) => Some(s.clone()),
                serde_json::Value::Array(arr) => arr
                    .iter()
                    .filter_map(|item| item.get("text").and_then(|t| t.as_str()))
                    .next()
                    .map(|t| t.to_string()),
                _ => None,
            };
            if let Some(text) = text_opt {
                result["prompt"] = serde_json::json!(text);
            }
        }
    }
}

#[cfg(test)]
mod volcengine_video_default_tests {
    use super::build_volcengine_content_body;
    use serde_json::json;

    #[test]
    fn execution_expiry_defaults_to_48_hours() {
        let body = build_volcengine_content_body("video-model", &json!({"content": []}));
        assert_eq!(body["execution_expires_after"], json!(172800));
    }

    #[test]
    fn explicit_execution_expiry_is_preserved() {
        let body = build_volcengine_content_body(
            "video-model",
            &json!({"content": [], "execution_expires_after": 3600}),
        );
        assert_eq!(body["execution_expires_after"], json!(3600));
    }
}

#[cfg(test)]
mod volcengine_video_required_tests {
    use super::{
        build_volcengine_content_body, validate_volcengine_video_required_fields, ResolvedForward,
    };
    use serde_json::json;

    fn volcengine() -> ResolvedForward {
        ResolvedForward {
            target_type: "volcengine".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn missing_prompt_is_rejected() {
        let body = build_volcengine_content_body("m", &json!({"duration": 5}));
        assert_eq!(body["content"], json!([]));
        let err = validate_volcengine_video_required_fields(&volcengine(), &body).unwrap_err();
        assert!(err.to_string().contains("提示词必填"));
    }

    #[test]
    fn media_only_without_text_accepted() {
        let body = build_volcengine_content_body(
            "m",
            &json!({"duration": 5, "images": ["https://example.com/a.png"]}),
        );
        assert_eq!(body["content"][0]["type"], json!("image_url"));
        assert!(validate_volcengine_video_required_fields(&volcengine(), &body).is_ok());
    }

    #[test]
    fn duration_still_required_for_media_only() {
        let body = build_volcengine_content_body(
            "m",
            &json!({"images": ["https://example.com/a.png"]}),
        );
        let err = validate_volcengine_video_required_fields(&volcengine(), &body).unwrap_err();
        assert!(err.to_string().contains("时长必填"));
    }

    #[test]
    fn missing_duration_is_rejected() {
        let body = build_volcengine_content_body("m", &json!({"prompt": "a cat"}));
        let err = validate_volcengine_video_required_fields(&volcengine(), &body).unwrap_err();
        assert!(err.to_string().contains("时长必填"));
    }

    #[test]
    fn prompt_and_duration_accepted() {
        let body = build_volcengine_content_body("m", &json!({"prompt": "a cat", "duration": 5}));
        assert!(validate_volcengine_video_required_fields(&volcengine(), &body).is_ok());
    }

    #[test]
    fn content_passthrough_with_text_accepted() {
        let body = build_volcengine_content_body(
            "m",
            &json!({"duration": -1, "content": [{"type": "text", "text": "hi"}]}),
        );
        assert!(validate_volcengine_video_required_fields(&volcengine(), &body).is_ok());
    }

    #[test]
    fn other_targets_are_not_checked() {
        assert!(validate_volcengine_video_required_fields(
            &ResolvedForward::default(),
            &json!({})
        )
        .is_ok());
    }

    #[test]
    fn draft_task_reference_accepted_without_prompt_or_duration() {
        // 样片→正式：content 仅含 draft_task 引用项，按官方契约不传 prompt/媒体/duration
        let body = build_volcengine_content_body(
            "doubao-seedance-2-5",
            &json!({
                "content": [{"type": "draft_task", "draft_task": {"id": "task_u3kP9Ewf"}}],
                "resolution": "4k",
                "watermark": false
            }),
        );
        // 引用项原样保留，且构建器不注入默认 duration
        assert_eq!(body["content"][0]["type"], json!("draft_task"));
        assert_eq!(body["content"][0]["draft_task"]["id"], json!("task_u3kP9Ewf"));
        assert!(body.get("duration").is_none());
        assert!(validate_volcengine_video_required_fields(&volcengine(), &body).is_ok());
    }

    #[test]
    fn draft_task_empty_id_is_rejected() {
        // id 为空串不是有效引用，仍按文生视频缺提示词拦截
        let body = build_volcengine_content_body(
            "m",
            &json!({"content": [{"type": "draft_task", "draft_task": {"id": "  "}}]}),
        );
        let err = validate_volcengine_video_required_fields(&volcengine(), &body).unwrap_err();
        assert!(err.to_string().contains("提示词必填"));
    }

    #[test]
    fn draft_task_missing_id_is_rejected() {
        let body = build_volcengine_content_body(
            "m",
            &json!({"content": [{"type": "draft_task", "draft_task": {}}]}),
        );
        let err = validate_volcengine_video_required_fields(&volcengine(), &body).unwrap_err();
        assert!(err.to_string().contains("提示词必填"));
    }

    #[test]
    fn fresh_text_to_video_still_requires_prompt_and_duration() {
        // 无 draft_task 的普通文生视频：两项必填校验维持原样
        let no_prompt = build_volcengine_content_body("m", &json!({"duration": 5}));
        assert!(validate_volcengine_video_required_fields(&volcengine(), &no_prompt)
            .unwrap_err()
            .to_string()
            .contains("提示词必填"));
        let no_duration = build_volcengine_content_body("m", &json!({"prompt": "a cat"}));
        assert!(validate_volcengine_video_required_fields(&volcengine(), &no_duration)
            .unwrap_err()
            .to_string()
            .contains("时长必填"));
    }
}

#[cfg(test)]
mod extra_headers_tests {
    use super::{append_extra_headers, build_auth_headers, is_protected_extra_header, ResolvedForward};

    fn resolved_with(extra: Vec<(String, String)>) -> ResolvedForward {
        ResolvedForward {
            extra_headers: extra,
            ..Default::default()
        }
    }

    #[test]
    fn custom_headers_appended_after_auth() {
        let r = resolved_with(vec![("X-TFK-Video-Receipt".to_string(), "ark".to_string())]);
        let headers = build_auth_headers(&r, "sk-test", true);
        assert_eq!(
            headers.last(),
            Some(&("X-TFK-Video-Receipt".to_string(), "ark".to_string()))
        );
        assert_eq!(headers[0].0, "Authorization");
    }

    #[test]
    fn protected_keys_are_skipped() {
        for name in [
            "Authorization",
            "x-api-key",
            "ANTHROPIC-VERSION",
            "X-Api-Resource-Id",
            "X-DashScope-Async",
            "x-tc-action",
            "Content-Type",
            "Content-Length",
            "Host",
            "cookie",
        ] {
            assert!(is_protected_extra_header(name), "{} 应受保护", name);
        }
        let r = resolved_with(vec![
            ("Authorization".to_string(), "Bearer evil".to_string()),
            ("X-Ok".to_string(), "1".to_string()),
        ]);
        let headers = build_auth_headers(&r, "sk-test", true);
        assert!(!headers.iter().any(|(_, v)| v == "Bearer evil"));
        assert_eq!(headers.last().unwrap().0, "X-Ok");
    }

    #[test]
    fn crlf_and_empty_names_are_skipped() {
        let mut out = vec![("Authorization".to_string(), "Bearer sk".to_string())];
        append_extra_headers(
            &mut out,
            &[
                ("X-Inject".to_string(), "a\r\nX-Evil: 1".to_string()),
                ("X-Bad\nName".to_string(), "v".to_string()),
                ("".to_string(), "v".to_string()),
                ("X-Good".to_string(), "v".to_string()),
            ],
        );
        assert_eq!(out.len(), 2);
        assert_eq!(out.last().unwrap().0, "X-Good");
    }

    #[test]
    fn no_extra_config_keeps_headers_unchanged() {
        let r = resolved_with(vec![]);
        let headers = build_auth_headers(&r, "sk-test", false);
        assert_eq!(headers, vec![("Authorization".to_string(), "Bearer sk-test".to_string())]);
    }
}

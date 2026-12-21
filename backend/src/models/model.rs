/*
 * tokensbyte opensource
 * (c) 2026 tokensbyte.ai
 * @copyright      Copyright netbcloud/wstianxia
 * @license        MIT (https://www.tokensbyte.ai/)
 */

#![allow(dead_code)]
use chrono::Datelike;
use crate::time_system::DbTs;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct Model {
    pub id: i64,
    pub mid: String, // 6位系统识别码，永久不变
    pub name: String,
    pub model_id: String,
    #[sqlx(default)]
    pub original_id: String,
    #[sqlx(default)]
    pub model_id_alias: String, // 模型ID别名映射值，非空时上游请求使用此ID替代model_id
    pub provider_id: Option<i64>,
    pub type_id: Option<i64>,
    pub api_provider_id: Option<i64>,
    pub group_ratios: String, // {"default": 1.0, "vip": 0.8}
    pub billing_rule_id: Option<i64>,
    pub pre_deduction: f64,
    pub is_active: i32,
    pub forward_rule_ids: Option<String>,
    pub enable_log_content: i32,
    #[sqlx(default)]
    pub site_discount: f64, // 折扣限价倍率（开启时折扣不低于此值，1.0=原价）
    #[sqlx(default)]
    pub site_discount_enabled: i32, // 折扣限价开关（0=关，1=开）
    #[sqlx(default)]
    pub global_discount: f64, // 全站折扣倍率
    #[sqlx(default)]
    pub global_discount_enabled: i32, // 全站折扣开关（0=关，1=开）
    #[sqlx(default)]
    pub logo: Option<String>,
    #[sqlx(default)]
    pub remark: Option<String>,
    #[sqlx(default)]
    pub description: Option<String>,
    #[sqlx(default)]
    pub feature_attributes: Option<String>,
    /// 1=系统预设，0=自定义
    #[sqlx(default)]
    #[serde(default)]
    pub is_system: i32,
    pub created_at: DbTs,
    pub updated_at: DbTs,
    #[sqlx(default)]
    pub type_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct BillingRule {
    pub id: i64,
    pub name: String,
    pub billing_type: String,
    pub prompt_rate: f64,
    pub completion_rate: f64,
    #[sqlx(default)]
    pub cached_rate: f64,
    #[sqlx(default)]
    pub claude_cache_creation_rate: f64,
    #[sqlx(default)]
    pub claude_cache_read_rate: f64,
    pub fixed_rate: f64,
    pub duration_rate: f64,
    pub billing_rule: String,
    pub pricing_tiers: String,
    pub extended_config: String,
    #[sqlx(default)]
    pub provider_id: Option<i64>,
    #[sqlx(default)]
    pub type_id: Option<i64>,
    pub is_active: i32,
    pub is_system: i32,
    pub pid: String,
    #[sqlx(default)]
    pub pricing_type: String,
    #[sqlx(default)]
    pub sort_order: i32,
    pub created_at: DbTs,
    pub updated_at: DbTs,
    #[sqlx(default)]
    #[serde(default = "default_applied_multiplier")]
    pub applied_multiplier: f64,
    #[sqlx(default)]
    #[serde(skip)]
    pub is_multiplier_applied: bool,
}

fn default_applied_multiplier() -> f64 {
    1.0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimeMultiplier {
    #[serde(default)]
    pub start: String,
    #[serde(default)]
    pub end: String,
    pub multiplier: f64,
    /// ISO 星期 1=周一 … 7=周日。空或缺省 = 每天
    #[serde(default, deserialize_with = "deserialize_days")]
    pub days: Vec<u8>,
    /// 勾选日全天生效，不看 start/end；与同日时段并存时时段优先
    #[serde(default)]
    pub all_day: bool,
}

fn deserialize_days<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
    Ok(Option::<Vec<u8>>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug, Clone, Deserialize)]
struct TimeMultiplierConfig {
    #[serde(default)]
    enable_time_multipliers: bool,
    #[serde(default)]
    invert_time_multipliers: bool,
    /// 反向开启时，未命中时段且当天没有全天规则时用此倍率；缺省则兼容旧逻辑 `1/窗口倍率`
    #[serde(default)]
    invert_remainder_multiplier: Option<f64>,
    #[serde(default)]
    time_multipliers: Vec<TimeMultiplier>,
}

pub const TIME_MULTIPLIER_SCHEMA_KEY: &str = "time_multiplier_schema_version";

pub fn has_weekly_time_multiplier_schema(config: &serde_json::Value) -> bool {
    config.get(TIME_MULTIPLIER_SCHEMA_KEY).and_then(|v| v.as_u64()) == Some(2)
}

pub fn validate_v2_time_multiplier_config(raw: &serde_json::Value) -> Result<(), String> {
    use chrono::Timelike;
    let config: TimeMultiplierConfig = serde_json::from_value(raw.clone())
        .map_err(|_| "时段倍率配置格式无效".to_string())?;
    if !config.enable_time_multipliers {
        return if config.time_multipliers.is_empty() && config.invert_remainder_multiplier.is_none() {
            Ok(())
        } else {
            Err("关闭时段倍率后请移除时段和未规划倍率".to_string())
        };
    }
    let valid_rate = |rate: f64| rate.is_finite() && rate >= 0.0;
    if !config.invert_remainder_multiplier.is_some_and(valid_rate) {
        return Err("请填写有效的未规划时段倍率".to_string());
    }
    if !(1..=100).contains(&config.time_multipliers.len()) {
        return Err("已开启时段倍率，请设置 1 至 100 条规则".to_string());
    }
    let mut all_day = [false; 7];
    let mut intervals: [Vec<(u32, u32)>; 7] = std::array::from_fn(|_| Vec::new());
    for item in config.time_multipliers {
        if !valid_rate(item.multiplier) || item.days.iter().any(|d| !(1..=7).contains(d)) {
            return Err("时段倍率或星期无效".to_string());
        }
        let days = if item.days.is_empty() { (1..=7).collect() } else { item.days };
        if item.all_day {
            if !item.start.is_empty() || !item.end.is_empty() {
                return Err("全天规则不能同时设置时段".to_string());
            }
            for day in days {
                let slot = &mut all_day[usize::from(day - 1)];
                if *slot {
                    return Err("同一天不能设置多条全天规则".to_string());
                }
                *slot = true;
            }
            continue;
        }
        let minute = |s: &str| {
            chrono::NaiveTime::parse_from_str(s, "%H:%M")
                .ok()
                .filter(|t| t.format("%H:%M").to_string() == s)
                .map(|t| t.num_seconds_from_midnight() / 60)
        };
        let (Some(start), Some(end)) = (minute(&item.start), minute(&item.end)) else {
            return Err("时段必须使用 HH:mm 格式".to_string());
        };
        if start == end {
            return Err("时段的起止时间不能相同".to_string());
        }
        for day in days {
            let idx = usize::from(day - 1);
            if start < end {
                intervals[idx].push((start, end));
            } else {
                intervals[idx].push((start, 1440));
                if end > 0 {
                    intervals[(idx + 1) % 7].push((0, end));
                }
            }
        }
    }
    for day in &mut intervals {
        day.sort_unstable();
        if day.windows(2).any(|p| p[1].0 < p[0].1) {
            return Err("时间段有重叠，请修正".to_string());
        }
    }
    Ok(())
}

#[derive(Deserialize)]
struct LegacyTimeMultiplier {
    start: String,
    end: String,
    multiplier: f64,
}

// Existing rules, and writes made by the previous API, keep the exact v1
// pricing behavior. Only an explicit v2 save opts a rule into weekly pricing.
fn resolve_legacy_time_multiplier(
    config: &serde_json::Value,
    current_time: chrono::NaiveTime,
) -> f64 {
    let Some(rows) = config.get("time_multipliers") else { return 1.0 };
    let Ok(rows) = serde_json::from_value::<Vec<LegacyTimeMultiplier>>(rows.clone()) else {
        return 1.0;
    };
    for item in rows {
        let Ok(start) = chrono::NaiveTime::parse_from_str(&item.start, "%H:%M") else { continue };
        let Ok(end) = chrono::NaiveTime::parse_from_str(&item.end, "%H:%M") else { continue };
        if if start > end {
            current_time >= start || current_time < end
        } else {
            current_time >= start && current_time < end
        } {
            return item.multiplier;
        }
    }
    1.0
}

fn resolve_config_time_multiplier(
    config: serde_json::Value,
    current_time: chrono::NaiveTime,
    weekday: chrono::Weekday,
) -> f64 {
    if config.get("enable_time_multipliers").and_then(|v| v.as_bool()) != Some(true) {
        return 1.0;
    }
    if !has_weekly_time_multiplier_schema(&config) {
        return resolve_legacy_time_multiplier(&config, current_time);
    }
    let Ok(config) = serde_json::from_value::<TimeMultiplierConfig>(config) else {
        return 1.0;
    };
    resolve_time_multiplier(
        &config.time_multipliers,
        config.invert_time_multipliers,
        config.invert_remainder_multiplier,
        current_time,
        weekday,
    )
}

fn prev_weekday(weekday: chrono::Weekday) -> chrono::Weekday {
    use chrono::Weekday::*;
    match weekday {
        Mon => Sun,
        Tue => Mon,
        Wed => Tue,
        Thu => Wed,
        Fri => Thu,
        Sat => Fri,
        Sun => Sat,
    }
}

fn weekday_applies(days: &[u8], weekday: chrono::Weekday) -> bool {
    if days.is_empty() {
        return true;
    }
    let n = weekday.number_from_monday() as u8;
    days.contains(&n)
}

fn invert_remainder(multipliers: &[TimeMultiplier], weekday: chrono::Weekday) -> f64 {
    let Some(item) = multipliers
        .iter()
        .find(|item| !item.all_day && weekday_applies(&item.days, weekday))
    else {
        return 1.0;
    };
    if item.multiplier <= 0.0 {
        1.0
    } else {
        1.0 / item.multiplier
    }
}

fn invert_rest_rate(
    multipliers: &[TimeMultiplier],
    weekday: chrono::Weekday,
    remainder: Option<f64>,
) -> f64 {
    if !multipliers
        .iter()
        .any(|item| !item.all_day && weekday_applies(&item.days, weekday))
    {
        return 1.0;
    }
    if let Some(r) = remainder {
        if r >= 0.0 {
            return r;
        }
    }
    invert_remainder(multipliers, weekday)
}

fn day_has_all_day(multipliers: &[TimeMultiplier], weekday: chrono::Weekday) -> bool {
    multipliers
        .iter()
        .any(|item| item.all_day && weekday_applies(&item.days, weekday))
}

/// 半开区间 `[start, end)`；跨天窗口归属起始日，次日凌晨仍按起始日的 `days` 判定
fn interval_matches(
    item: &TimeMultiplier,
    current_time: chrono::NaiveTime,
    weekday: chrono::Weekday,
) -> bool {
    if item.all_day {
        return false;
    }
    let Ok(start_t) = chrono::NaiveTime::parse_from_str(&item.start, "%H:%M") else {
        return false;
    };
    let Ok(end_t) = chrono::NaiveTime::parse_from_str(&item.end, "%H:%M") else {
        return false;
    };
    if start_t > end_t {
        if current_time >= start_t {
            weekday_applies(&item.days, weekday)
        } else if current_time < end_t {
            weekday_applies(&item.days, prev_weekday(weekday))
        } else {
            false
        }
    } else {
        current_time >= start_t
            && current_time < end_t
            && weekday_applies(&item.days, weekday)
    }
}

fn resolve_time_multiplier(
    multipliers: &[TimeMultiplier],
    invert: bool,
    remainder: Option<f64>,
    current_time: chrono::NaiveTime,
    weekday: chrono::Weekday,
) -> f64 {
    if multipliers.is_empty() {
        return 1.0;
    }
    let matched = multipliers
        .iter()
        .find(|item| interval_matches(item, current_time, weekday));
    if let Some(item) = matched {
        // 未填剩余倍率时保持旧反向：窗口改成 1.00；填了则窗口用填写值（即模型当前价）
        if invert && remainder.is_none() && !day_has_all_day(multipliers, weekday) {
            return 1.0;
        }
        return item.multiplier;
    }
    if let Some(item) = multipliers
        .iter()
        .find(|item| item.all_day && weekday_applies(&item.days, weekday))
    {
        return item.multiplier;
    }
    // 未规划倍率是一等配置：只要填了就生效，不必再开 invert。
    // 旧反向（invert 且未填剩余）仍走倒数。
    if remainder.is_some() || invert {
        invert_rest_rate(multipliers, weekday, remainder)
    } else {
        1.0
    }
}

impl BillingRule {
    /// 按站点默认时区取「当前时刻」的时段倍率（请求开始时锁定用）
    pub fn get_current_multiplier(&self, default_tz: &str) -> f64 {
        let tz: chrono_tz::Tz = default_tz.parse().unwrap_or(chrono_tz::Asia::Shanghai);
        let local_now = chrono::Utc::now().with_timezone(&tz);
        self.multiplier_at_local_datetime(local_now.time(), local_now.weekday())
    }

    /// 按给定本地时钟与星期匹配时段倍率
    pub fn multiplier_at_local_datetime(
        &self,
        current_time: chrono::NaiveTime,
        weekday: chrono::Weekday,
    ) -> f64 {
        let Ok(config) = serde_json::from_str(&self.extended_config) else {
            return 1.0;
        };
        resolve_config_time_multiplier(config, current_time, weekday)
    }

    /// 将当前时刻倍率写入 `applied_multiplier`（请求开始锁定）
    pub fn lock_time_multiplier(&mut self, default_tz: &str) {
        self.applied_multiplier = self.get_current_multiplier(default_tz);
    }
}

#[cfg(test)]
mod time_multiplier_tests {
    use super::*;
    use chrono::{NaiveTime, Weekday};

    fn at(h: u32, m: u32) -> NaiveTime {
        NaiveTime::from_hms_opt(h, m, 0).unwrap()
    }

    fn tm(start: &str, end: &str, mul: f64, days: &[u8], all_day: bool) -> TimeMultiplier {
        TimeMultiplier {
            start: start.to_string(),
            end: end.to_string(),
            multiplier: mul,
            days: days.to_vec(),
            all_day,
        }
    }

    #[test]
    fn unversioned_rules_match_previous_production_prices_all_week() {
        let config = serde_json::json!({
            "enable_time_multipliers": true,
            "invert_time_multipliers": true,
            "invert_remainder_multiplier": 0,
            "time_multipliers": [
                {"start":"22:00","end":"02:00","multiplier":0.4,"days":[7],"all_day":true},
                {"start":"01:00","end":"03:00","multiplier":2,"days":"old ignored value"},
                {"start":"09:00","end":"12:00","multiplier":0.5,"days":[1]},
                {"start":"bad","end":"20:00","multiplier":9}
            ]
        });
        for day in [Weekday::Mon, Weekday::Tue, Weekday::Wed, Weekday::Thu, Weekday::Fri, Weekday::Sat, Weekday::Sun] {
            for minute in 0..1440 {
                let expected = match minute {
                    0..=119 | 1320..=1439 => 0.4,
                    120..=179 => 2.0,
                    540..=719 => 0.5,
                    _ => 1.0,
                };
                assert_eq!(resolve_config_time_multiplier(config.clone(), at(minute / 60, minute % 60), day), expected);
            }
        }
        let malformed = serde_json::json!({
            "enable_time_multipliers": true,
            "time_multipliers": [
                {"start":"09:00","end":"12:00","multiplier":0.5},
                {"multiplier":1.1,"all_day":true}
            ]
        });
        assert_eq!(resolve_config_time_multiplier(malformed, at(10, 0), Weekday::Mon), 1.0);
    }

    #[test]
    fn weekly_schema_validates_and_prices_explicit_rules() {
        let mut config = serde_json::json!({
            "time_multiplier_schema_version": 2,
            "enable_time_multipliers": true,
            "invert_remainder_multiplier": 0,
            "time_multipliers": [
                {"start":"22:00","end":"02:00","multiplier":0.4,"days":[7]},
                {"start":"09:00","end":"12:00","multiplier":0.5,"days":[1]},
                {"multiplier":0.7,"all_day":true,"days":[2]}
            ]
        });
        assert!(validate_v2_time_multiplier_config(&config).is_ok());
        for (day, h, m, expected) in [
            (Weekday::Sun, 22, 0, 0.4), (Weekday::Mon, 1, 59, 0.4),
            (Weekday::Mon, 2, 0, 0.0), (Weekday::Mon, 10, 0, 0.5),
            (Weekday::Tue, 10, 0, 0.7), (Weekday::Wed, 0, 0, 1.0),
        ] {
            assert_eq!(resolve_config_time_multiplier(config.clone(), at(h, m), day), expected);
        }
        config["time_multipliers"][1]["start"] = serde_json::json!("01:59");
        assert!(validate_v2_time_multiplier_config(&config).is_err());
        config["time_multipliers"][1]["start"] = serde_json::json!("02:00");
        assert!(validate_v2_time_multiplier_config(&config).is_ok());
        config["time_multipliers"][2]["days"] = serde_json::json!([8]);
        assert!(validate_v2_time_multiplier_config(&config).is_err());
    }

    #[test]
    fn weekday_gates_window() {
        let items = vec![tm("09:00", "12:00", 0.5, &[1], false)];
        assert_eq!(
            resolve_time_multiplier(&items, false, None, at(10, 0), Weekday::Mon),
            0.5
        );
        assert_eq!(
            resolve_time_multiplier(&items, false, None, at(10, 0), Weekday::Tue),
            1.0
        );
    }

    #[test]
    fn empty_days_means_every_day() {
        let items = vec![tm("09:00", "12:00", 0.5, &[], false)];
        assert_eq!(
            resolve_time_multiplier(&items, false, None, at(10, 0), Weekday::Sun),
            0.5
        );
    }

    #[test]
    fn all_day_loses_to_narrower_window() {
        let items = vec![
            tm("09:00", "12:00", 0.5, &[1], false),
            tm("", "", 0.7, &[1], true),
        ];
        assert_eq!(
            resolve_time_multiplier(&items, false, None, at(10, 0), Weekday::Mon),
            0.5
        );
        assert_eq!(
            resolve_time_multiplier(&items, false, None, at(15, 0), Weekday::Mon),
            0.7
        );
        assert_eq!(
            resolve_time_multiplier(&items, false, None, at(10, 0), Weekday::Tue),
            1.0
        );
    }

    #[test]
    fn overnight_window_belongs_to_start_day() {
        let items = vec![tm("22:00", "02:00", 0.4, &[5], false)];
        assert_eq!(
            resolve_time_multiplier(&items, false, None, at(23, 0), Weekday::Fri),
            0.4
        );
        assert_eq!(
            resolve_time_multiplier(&items, false, None, at(1, 0), Weekday::Sat),
            0.4
        );
        assert_eq!(
            resolve_time_multiplier(&items, false, None, at(1, 0), Weekday::Fri),
            1.0
        );
    }

    #[test]
    fn invert_window_and_remainder() {
        let items = vec![tm("10:00", "12:00", 2.0, &[1], false)];
        // 旧反向：窗口按 1.00，其余取倒数
        assert_eq!(
            resolve_time_multiplier(&items, true, None, at(11, 0), Weekday::Mon),
            1.0
        );
        assert_eq!(
            resolve_time_multiplier(&items, true, None, at(0, 0), Weekday::Mon),
            0.5
        );
        // 显式剩余倍率：窗口用填写倍率，其余用剩余倍率
        assert_eq!(
            resolve_time_multiplier(&items, true, Some(0.8), at(11, 0), Weekday::Mon),
            2.0
        );
        assert_eq!(
            resolve_time_multiplier(&items, true, Some(0.8), at(0, 0), Weekday::Mon),
            0.8
        );
    }

    #[test]
    fn remainder_without_invert_applies_outside_window() {
        let items = vec![tm("09:00", "12:00", 0.5, &[], false)];
        assert_eq!(
            resolve_time_multiplier(&items, false, Some(0.9), at(15, 0), Weekday::Wed),
            0.9
        );
    }

    #[test]
    fn days_json_defaults_and_parses() {
        let m: TimeMultiplier = serde_json::from_value(serde_json::json!({
            "start": "09:00", "end": "12:00", "multiplier": 0.5
        }))
        .unwrap();
        assert!(m.days.is_empty());
        assert!(!m.all_day);

        let m: TimeMultiplier = serde_json::from_value(serde_json::json!({
            "start": "", "end": "", "multiplier": 0.7, "days": [1, 3, 5], "all_day": true
        }))
        .unwrap();
        assert_eq!(m.days, vec![1, 3, 5]);
        assert!(m.all_day);
    }
}

#[derive(Debug, Deserialize)]
pub struct CreateBillingRuleRequest {
    pub name: String,
    pub billing_type: String,
    pub prompt_rate: f64,
    pub completion_rate: f64,
    #[serde(default)]
    pub cached_rate: f64,
    #[serde(default)]
    pub claude_cache_creation_rate: f64,
    #[serde(default)]
    pub claude_cache_read_rate: f64,
    pub fixed_rate: f64,
    pub duration_rate: f64,
    pub billing_rule: String,
    pub pricing_tiers: Option<serde_json::Value>,
    pub extended_config: Option<serde_json::Value>,
    pub provider_id: Option<i64>,
    pub type_id: Option<i64>,
    #[serde(default = "default_active")]
    pub is_active: i32,
    pub pid: Option<String>,
    #[serde(default = "default_pricing_type")]
    pub pricing_type: String,
    pub sort_order: Option<i32>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateBillingRuleRequest {
    pub name: Option<String>,
    pub billing_type: Option<String>,
    pub prompt_rate: Option<f64>,
    pub completion_rate: Option<f64>,
    pub cached_rate: Option<f64>,
    pub claude_cache_creation_rate: Option<f64>,
    pub claude_cache_read_rate: Option<f64>,
    pub fixed_rate: Option<f64>,
    pub duration_rate: Option<f64>,
    pub billing_rule: Option<String>,
    pub pricing_tiers: Option<serde_json::Value>,
    pub extended_config: Option<serde_json::Value>,
    pub provider_id: Option<i64>,
    pub type_id: Option<i64>,
    pub is_active: Option<i32>,
    pub pid: Option<String>,
    pub pricing_type: Option<String>,
    pub sort_order: Option<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PricingTier {
    pub max_prompt_tokens: f64,
    pub max_completion_tokens: Option<f64>,
    // ---- 常规费率 ----
    pub prompt_rate: f64,
    pub completion_rate: f64,
    /// 缓存命中(非音频)费率(/1M)，#[serde(default)] 兼容旧数据
    #[serde(default)]
    pub cached_rate: f64,
    /// 缓存写入费率(/1M)，GPT-5.6+ 等；未填则写入量并入未缓存输入按 prompt_rate
    #[serde(default)]
    pub cache_write_rate: f64,
    /// 输入(音频)费率(/1M)，豆包聊天分离计价
    #[serde(default)]
    pub audio_prompt_rate: f64,
    /// 缓存命中(音频)费率(/1M)
    #[serde(default)]
    pub audio_cached_rate: f64,
    // ---- 低延迟费率 (service_tier=fast) ----
    /// 低延迟·输入(非音频)费率(/1M)
    #[serde(default)]
    pub fast_prompt_rate: f64,
    /// 低延迟·输出费率(/1M)
    #[serde(default)]
    pub fast_completion_rate: f64,
    /// 低延迟·缓存命中(非音频)费率(/1M)
    #[serde(default)]
    pub fast_cached_rate: f64,
    /// 低延迟·输入(音频)费率(/1M)
    #[serde(default)]
    pub fast_audio_prompt_rate: f64,
    /// 低延迟·缓存命中(音频)费率(/1M)
    #[serde(default)]
    pub fast_audio_cached_rate: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct ForwardRule {
    pub id: i64,
    pub name: String,
    pub rule_type: String,
    pub category: String,
    pub config_json: String,
    pub description: Option<String>,
    pub is_active: i32,
    pub is_system: i32, // 1 for built-in, 0 for custom
    pub eid: String,
    #[sqlx(default)]
    pub sort_order: i32,
    pub created_at: DbTs,
    pub updated_at: DbTs,
}

#[derive(Debug, Deserialize)]
pub struct CreateRuleRequest {
    pub name: String,
    pub rule_type: String,
    pub category: Option<String>,
    pub config_json: Option<String>,
    pub description: Option<String>,
    #[serde(default = "default_active")]
    pub is_active: i32,
    pub eid: Option<String>,
    pub sort_order: Option<i32>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateRuleRequest {
    pub name: Option<String>,
    pub rule_type: Option<String>,
    pub category: Option<String>,
    pub config_json: Option<String>,
    pub description: Option<String>,
    pub is_active: Option<i32>,
    pub eid: Option<String>,
    pub sort_order: Option<i32>,
}

pub fn default_active() -> i32 {
    1
}

pub fn default_pricing_type() -> String {
    "custom".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct ModelProvider {
    pub id: i64,
    pub name: String,
    #[sqlx(default)]
    pub name_en: String,
    pub sort_order: i32,
    pub is_active: i32,
    #[serde(default)]
    pub is_system: i32,
    pub remark: Option<String>,
    #[sqlx(default)]
    pub logo: Option<String>,
    #[sqlx(default)]
    pub model_count: i64,
    pub created_at: DbTs,
    pub updated_at: DbTs,
}

#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct ModelType {
    pub id: i64,
    pub name: String,
    #[sqlx(default)]
    pub name_en: String,
    pub sort_order: i32,
    pub is_active: i32,
    #[serde(default)]
    pub is_system: i32,
    #[sqlx(default)]
    pub logo: Option<String>,
    #[sqlx(default)]
    pub default_features: Option<String>,
    #[sqlx(default)]
    pub model_count: i64,
    pub created_at: DbTs,
    pub updated_at: DbTs,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct ClassificationCount {
    pub id: Option<i64>,
    pub name: String,
    #[sqlx(default)]
    pub name_en: String,
    #[serde(default)]
    pub is_system: i32,
    #[sqlx(default)]
    pub logo: Option<String>,
    pub count: i64,
}

#[derive(Debug, Serialize)]
pub struct ClassificationsResponse {
    pub providers: Vec<ClassificationCount>,
    pub api_providers: Vec<ClassificationCount>,
    pub types: Vec<ClassificationCount>,
}

#[derive(Debug, Deserialize)]
pub struct CreateModelRequest {
    pub name: String,
    pub model_id: String,
    pub original_id: Option<String>,
    pub model_id_alias: Option<String>,
    pub provider_id: Option<i64>,
    pub type_id: Option<i64>,
    pub api_provider_id: Option<i64>,
    pub group_ratios: Option<serde_json::Value>,
    pub billing_rule_id: Option<i64>,
    pub pre_deduction: Option<f64>,
    pub forward_rule_ids: Option<Vec<i64>>,
    pub is_active: Option<i32>,
    pub enable_log_content: Option<i32>,
    pub site_discount: Option<f64>,
    pub site_discount_enabled: Option<i32>,
    pub global_discount: Option<f64>,
    pub global_discount_enabled: Option<i32>,
    pub logo: Option<String>,
    pub remark: Option<String>,
    pub description: Option<String>,
    pub feature_attributes: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateModelRequest {
    pub name: Option<String>,
    pub model_id: Option<String>,
    pub original_id: Option<String>,
    pub model_id_alias: Option<String>,
    pub provider_id: Option<i64>,
    pub type_id: Option<i64>,
    pub api_provider_id: Option<i64>,
    pub group_ratios: Option<serde_json::Value>,
    pub billing_rule_id: Option<i64>,
    pub pre_deduction: Option<f64>,
    pub is_active: Option<i32>,
    pub forward_rule_ids: Option<Vec<i64>>,
    pub enable_log_content: Option<i32>,
    pub site_discount: Option<f64>,
    pub site_discount_enabled: Option<i32>,
    pub global_discount: Option<f64>,
    pub global_discount_enabled: Option<i32>,
    pub logo: Option<String>,
    pub remark: Option<String>,
    pub description: Option<String>,
    pub feature_attributes: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ModelListResponse {
    pub data: Vec<Model>,
    pub total: i64,
}

#[derive(Debug, Deserialize)]
pub struct ClassificationRequest {
    pub name: String,
    pub name_en: Option<String>,
    pub sort_order: i32,
    pub is_active: i32,
    pub remark: Option<String>,
    pub logo: Option<String>,
}

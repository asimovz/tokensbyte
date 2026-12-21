/*
 * tokensbyte opensource
 * (c) 2026 tokensbyte.ai
 * @copyright      Copyright netbcloud/wstianxia
 * @license        MIT (https://www.tokensbyte.ai/)
 */

use crate::error::{AppError, AppResult};
use crate::models::{
    build_public_payment_channels, merge_payment_channels_ui, public_payment_status_from_channels,
    AgreementSettings, AllSettings, CurrencySettings, DatabaseSettings, GoogleOAuthSettings,
    LoginSettings, MarketingSettings, PaymentAlipaySettings, PaymentAllinpaySettings,
    PaymentBonuspaySettings, PaymentChannelsUiSettings, PaymentGatewayEnableFlags,
    PaymentHyperbcSettings, PaymentStripeSettings, PaymentWechatSettings,
    PublicMarketingSettings, PublicNotificationSettings, PublicRegistrationSettings,
    PublicSettings, RegistrationSettings, RelaySettings, SMTPSettings, SiteSettings, SmsSettings,
    StorageSettings, UpdateSettingsRequest, WechatOAuthSettings,
};
use crate::AppState;
use axum::{extract::State, Json};
use sqlx::postgres::PgPoolOptions;
use std::sync::Arc;

// ════════════════════════════════════════════════════════════════════════════
// 【安全原则】公开接口绝不暴露隐私数据（密钥、密码、Secret、数据库信息等）。
// get_public_settings 仅返回前端 UI 渲染所需的最小安全数据集。
// get_settings 返回完整设置，仅限管理员访问（通过 admin_middleware 保护）。
// 此原则必须被所有开发者（包括 AI）严格遵守。
// ════════════════════════════════════════════════════════════════════════════

/// 公开接口 — 返回前端 UI 渲染所需的安全配置，不含任何密钥/密码
pub async fn get_public_settings(
    State(state): State<Arc<AppState>>,
) -> AppResult<Json<PublicSettings>> {
    let site = get_setting(&state, "site_settings", default_site_settings()).await?;
    let currency = get_setting(&state, "currency_settings", default_currency_settings()).await?;
    let login = get_setting(&state, "login_settings", default_login_settings()).await?;
    let registration: RegistrationSettings = get_setting(
        &state,
        "registration_settings",
        default_registration_settings(),
    )
    .await?;
    let marketing: MarketingSettings =
        get_setting(&state, "marketing_settings", default_marketing_settings()).await?;
    let agreement = get_setting(&state, "agreement_settings", default_agreement_settings()).await?;
    let menu_config = get_setting(
        &state,
        "menu_config_settings",
        default_menu_config_settings(),
    )
    .await?;
    let notification: crate::models::NotificationSettings =
        get_setting(&state, "notification_settings", Default::default()).await?;

    // OAuth 仅提取 client_id / app_id，不暴露 secret
    let wechat_oauth_app_id =
        get_setting::<Option<crate::models::WechatOAuthSettings>>(&state, "wechat_oauth", None)
            .await?
            .and_then(|w| {
                if w.app_id.is_empty() {
                    None
                } else {
                    Some(w.app_id)
                }
            });
    let google_oauth_client_id =
        get_setting::<Option<crate::models::GoogleOAuthSettings>>(&state, "google_oauth", None)
            .await?
            .and_then(|g| {
                if g.client_id.is_empty() {
                    None
                } else {
                    Some(g.client_id)
                }
            });

    // 支付渠道仅提取 enabled 开关与展示元数据，不暴露任何密钥
    let wechat_cfg =
        get_setting::<Option<PaymentWechatSettings>>(&state, "payment_wechat", None).await?;
    let alipay_cfg =
        get_setting::<Option<PaymentAlipaySettings>>(&state, "payment_alipay", None).await?;
    let stripe_cfg =
        get_setting::<Option<PaymentStripeSettings>>(&state, "payment_stripe", None).await?;
    let bonuspay_cfg =
        get_setting::<Option<PaymentBonuspaySettings>>(&state, "payment_bonuspay", None).await?;
    let hyperbc_cfg =
        get_setting::<Option<PaymentHyperbcSettings>>(&state, "payment_hyperbc", None).await?;
    let allinpay_cfg =
        get_setting::<Option<PaymentAllinpaySettings>>(&state, "payment_allinpay", None).await?;
    let gateway = PaymentGatewayEnableFlags {
        wechat: wechat_cfg.as_ref().map_or(false, |p| p.enabled),
        alipay: alipay_cfg.as_ref().map_or(false, |p| p.enabled),
        stripe: stripe_cfg.as_ref().map_or(false, |p| p.enabled),
        bonuspay: bonuspay_cfg.as_ref().map_or(false, |p| p.enabled),
        hyperbc: hyperbc_cfg.as_ref().map_or(false, |p| p.enabled),
        allinpay: allinpay_cfg.as_ref().map_or(false, |p| p.enabled),
    };
    let channels_ui = merge_payment_channels_ui(
        get_setting::<Option<PaymentChannelsUiSettings>>(&state, "payment_channels_ui", None)
            .await?,
        &gateway,
    );
    let payment_channels = build_public_payment_channels(&channels_ui, &gateway);
    let payment = public_payment_status_from_channels(&payment_channels);

    Ok(Json(PublicSettings {
        is_open_source: cfg!(not(feature = "commercial_plugins")),
        site,
        currency,
        login,
        registration: PublicRegistrationSettings::from(&registration),
        marketing: PublicMarketingSettings::from(&marketing),
        payment,
        payment_channels,
        agreement,
        wechat_oauth_app_id,
        google_oauth_client_id,
        menu_config: Some(menu_config),
        notification: PublicNotificationSettings::from(&notification),
    }))
}

/// 管理员专属接口 — 返回完整设置（含所有密钥），需 admin_middleware 保护
pub async fn get_settings(State(state): State<Arc<AppState>>) -> AppResult<Json<AllSettings>> {
    let mut all = load_all_settings(&state).await?;
    // timesystem 固定 UTC，与站点 default_timezone（timedisplay）解耦
    all.server_timezone = Some(crate::time_system::TIMESYSTEM_TZ.to_string());
    all.server_time = Some(crate::time_system::utc_naive_string());
    Ok(Json(all))
}

pub async fn update_settings(
    State(state): State<Arc<AppState>>,
    Json(request): Json<UpdateSettingsRequest>,
) -> AppResult<Json<AllSettings>> {
    let mut currency_or_site_changed = false;
    if let Some(v) = request.site {
        let saved =
            merge_and_save_setting(&state, "site_settings", &v, default_site_settings()).await?;
        crate::relay::relay_settings::put_cached_site_timezone(saved.default_timezone);
        currency_or_site_changed = true;
    }
    if let Some(v) = request.currency {
        merge_and_save_setting(&state, "currency_settings", &v, default_currency_settings())
            .await?;
        currency_or_site_changed = true;
    }
    if let Some(v) = request.login {
        merge_and_save_setting(&state, "login_settings", &v, default_login_settings()).await?;
    }
    if let Some(v) = request.registration {
        merge_and_save_setting(
            &state,
            "registration_settings",
            &v,
            default_registration_settings(),
        )
        .await?;
    }
    if let Some(v) = request.smtp {
        merge_and_save_setting(&state, "smtp_settings", &v, default_smtp_settings()).await?;
    }
    // 短信余额提醒开关与余额模板 ID 跨配置校验（保存前合并预览，避免开了却发不了）
    if request.sms.is_some() || request.notification.is_some() {
        let current_sms =
            get_setting::<SmsSettings>(&state, "sms_settings", default_sms_settings()).await?;
        let current_notif = get_setting::<crate::models::NotificationSettings>(
            &state,
            "notification_settings",
            crate::models::NotificationSettings::default(),
        )
        .await?;
        let effective_sms = match &request.sms {
            Some(v) => merge_patch(&current_sms, v)?,
            None => current_sms,
        };
        let effective_notif = match &request.notification {
            Some(v) => merge_patch(&current_notif, v)?,
            None => current_notif,
        };
        crate::services::sms::ensure_balance_sms_config(
            effective_notif.sms_balance_notification,
            &effective_sms,
        )?;
    }
    if let Some(v) = request.sms {
        merge_and_save_setting(&state, "sms_settings", &v, default_sms_settings()).await?;
    }
    if let Some(v) = request.marketing {
        merge_and_save_setting(
            &state,
            "marketing_settings",
            &v,
            default_marketing_settings(),
        )
        .await?;
    }
    if request.database.is_some() {
        return Err(AppError::BadRequest(
            "数据库连接仅供查看，不能在后台修改。请设置环境变量 DATABASE_URL，或写入数据目录 .database_url 后重启。".to_string(),
        ));
    }
    if let Some(v) = request.payment_wechat {
        merge_and_save_setting::<PaymentWechatSettings>(
            &state,
            "payment_wechat",
            &v,
            Default::default(),
        )
        .await?;
    }
    if let Some(v) = request.payment_alipay {
        merge_and_save_setting::<PaymentAlipaySettings>(
            &state,
            "payment_alipay",
            &v,
            Default::default(),
        )
        .await?;
    }
    if let Some(v) = request.payment_stripe {
        merge_and_save_setting::<PaymentStripeSettings>(
            &state,
            "payment_stripe",
            &v,
            Default::default(),
        )
        .await?;
    }
    if let Some(v) = request.payment_bonuspay {
        merge_and_save_setting::<PaymentBonuspaySettings>(
            &state,
            "payment_bonuspay",
            &v,
            Default::default(),
        )
        .await?;
    }
    if let Some(v) = request.payment_hyperbc {
        merge_and_save_setting::<PaymentHyperbcSettings>(
            &state,
            "payment_hyperbc",
            &v,
            Default::default(),
        )
        .await?;
    }
    if let Some(v) = request.payment_allinpay {
        merge_and_save_setting::<PaymentAllinpaySettings>(
            &state,
            "payment_allinpay",
            &v,
            Default::default(),
        )
        .await?;
    }
    if let Some(v) = request.payment_channels_ui {
        merge_and_save_setting::<PaymentChannelsUiSettings>(
            &state,
            "payment_channels_ui",
            &v,
            Default::default(),
        )
        .await?;
    }
    if let Some(v) = request.google_oauth {
        merge_and_save_setting::<GoogleOAuthSettings>(
            &state,
            "google_oauth",
            &v,
            Default::default(),
        )
        .await?;
    }
    if let Some(v) = request.wechat_oauth {
        merge_and_save_setting::<WechatOAuthSettings>(
            &state,
            "wechat_oauth",
            &v,
            Default::default(),
        )
        .await?;
    }
    if let Some(v) = request.agreement {
        merge_and_save_setting(
            &state,
            "agreement_settings",
            &v,
            default_agreement_settings(),
        )
        .await?;
    }
    if let Some(v) = request.storage {
        merge_and_save_setting::<StorageSettings>(
            &state,
            "storage_settings",
            &v,
            Default::default(),
        )
        .await?;
    }
    if let Some(v) = request.menu_config {
        merge_and_save_setting(
            &state,
            "menu_config_settings",
            &v,
            default_menu_config_settings(),
        )
        .await?;
    }
    if let Some(v) = request.notification {
        merge_and_save_setting(
            &state,
            "notification_settings",
            &v,
            crate::models::NotificationSettings::default(),
        )
        .await?;
    }
    if let Some(v) = request.relay {
        let saved =
            merge_and_save_setting(&state, "relay_settings", &v, default_relay_settings()).await?;
        crate::relay::relay_settings::put_cached_relay_settings(saved);
    }

    if currency_or_site_changed {
        crate::api::plugins::notify_marketplace_data_changed(&state).await;
    }

    let mut all = load_all_settings(&state).await?;
    // timesystem 固定 UTC，与站点 default_timezone（timedisplay）解耦
    all.server_timezone = Some(crate::time_system::TIMESYSTEM_TZ.to_string());
    all.server_time = Some(crate::time_system::utc_naive_string());
    Ok(Json(all))
}

/// 发送测试邮件
pub async fn test_email(
    State(state): State<Arc<AppState>>,
    Json(body): Json<serde_json::Value>,
) -> AppResult<Json<serde_json::Value>> {
    let to = body["to"]
        .as_str()
        .ok_or_else(|| AppError::BadRequest("缺少收件邮箱 to".to_string()))?;
    let smtp =
        get_setting::<SMTPSettings>(&state, "smtp_settings", default_smtp_settings()).await?;
    let svc = crate::services::email::EmailService::new(&smtp)?;
    svc.send_test_email(to).await?;
    Ok(Json(
        serde_json::json!({"success": true, "message": "测试邮件发送成功"}),
    ))
}

/// 发送测试短信
pub async fn test_sms(
    State(state): State<Arc<AppState>>,
    Json(body): Json<serde_json::Value>,
) -> AppResult<Json<serde_json::Value>> {
    let mobile = body["mobile"]
        .as_str()
        .ok_or_else(|| AppError::BadRequest("缺少手机号 mobile".to_string()))?;
    let sms = get_setting::<SmsSettings>(&state, "sms_settings", default_sms_settings()).await?;
    if !sms.credentials_configured() {
        return Err(AppError::BadRequest("请先完善短信通知配置".to_string()));
    }
    let svc = crate::services::sms::SmsService::new(&sms);
    let sent = svc.send_verification_code(mobile, "666666").await?;
    Ok(Json(serde_json::json!({
        "success": true,
        "message": sent.accepted_message(mobile, "测试短信"),
        "serial_no": sent.serial_no,
        "request_id": sent.request_id,
        "phone": sent.phone,
    })))
}

/// 测试发送余额不足提醒（邮件 / 短信）
/// body: { channel: "email"|"sms", to?: email, mobile?: phone, balance?: "88.0000", threshold?: "100.0000",
///         subject?: "...", html?: "..." }
/// — balance/threshold/subject/html 仅邮件用；短信为无变量模板，只传 mobile
pub async fn test_low_balance_notification(
    State(state): State<Arc<AppState>>,
    Json(body): Json<serde_json::Value>,
) -> AppResult<Json<serde_json::Value>> {
    let channel = body["channel"]
        .as_str()
        .unwrap_or("email")
        .to_ascii_lowercase();
    let balance = body["balance"].as_str().unwrap_or("88.0000").to_string();
    let threshold = body["threshold"].as_str().unwrap_or("100.0000").to_string();

    let notif = get_setting::<crate::models::NotificationSettings>(
        &state,
        "notification_settings",
        crate::models::NotificationSettings::default(),
    )
    .await?;

    match channel.as_str() {
        "email" => {
            let to = body["to"]
                .as_str()
                .ok_or_else(|| AppError::BadRequest("缺少收件邮箱 to".to_string()))?;
            let smtp =
                get_setting::<SMTPSettings>(&state, "smtp_settings", default_smtp_settings())
                    .await?;
            if smtp.host.trim().is_empty() || smtp.from_address.trim().is_empty() {
                return Err(AppError::BadRequest(
                    "请先在「邮件通知」中完善 SMTP 配置".to_string(),
                ));
            }
            let subject_tpl = body["subject"]
                .as_str()
                .map(|s| s.to_string())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| {
                    if notif.low_balance_email_subject.trim().is_empty() {
                        crate::models::default_low_balance_email_subject()
                    } else {
                        notif.low_balance_email_subject.clone()
                    }
                });
            let html_tpl = body["html"]
                .as_str()
                .map(|s| s.to_string())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| {
                    if notif.low_balance_email_html.trim().is_empty() {
                        crate::models::default_low_balance_email_html()
                    } else {
                        notif.low_balance_email_html.clone()
                    }
                });
            let svc = crate::services::email::EmailService::new(&smtp)?;
            svc.send_low_balance_alert(to, &balance, &threshold, &subject_tpl, &html_tpl)
                .await?;
            Ok(Json(serde_json::json!({
                "success": true,
                "message": "余额提醒测试邮件已发送"
            })))
        }
        "sms" => {
            let mobile = body["mobile"]
                .as_str()
                .ok_or_else(|| AppError::BadRequest("缺少手机号 mobile".to_string()))?;
            let sms =
                get_setting::<SmsSettings>(&state, "sms_settings", default_sms_settings()).await?;
            if !sms.credentials_configured() {
                return Err(AppError::BadRequest(
                    "请先在「短信通知」中完善短信配置".to_string(),
                ));
            }
            crate::services::sms::ensure_balance_sms_config(true, &sms)?;
            let svc = crate::services::sms::SmsService::new(&sms);
            let sent = svc
                .send_balance_alert(mobile, sms.balance_template_id_effective())
                .await?;
            Ok(Json(serde_json::json!({
                "success": true,
                "message": sent.accepted_message(mobile, "余额提醒测试短信"),
                "serial_no": sent.serial_no,
                "request_id": sent.request_id,
                "phone": sent.phone,
            })))
        }
        _ => Err(AppError::BadRequest(
            "channel 仅支持 email 或 sms".to_string(),
        )),
    }
}

pub async fn verify_database(
    State(state): State<Arc<AppState>>,
) -> AppResult<Json<serde_json::Value>> {
    let url = match parse_postgres_url(&state.config.database_url) {
        Some(settings) => build_postgres_url(&settings),
        None => state.config.database_url.clone(),
    };
    match PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(std::time::Duration::from_secs(5))
        .connect(&url)
        .await
    {
        Ok(_) => Ok(Json(
            serde_json::json!({"success": true, "message": "连接成功"}),
        )),
        Err(e) => Ok(Json(
            serde_json::json!({"success": false, "message": format!("连接失败: {}", e)}),
        )),
    }
}

fn format_uptime_zh(secs: i64) -> String {
    let secs = secs.max(0);
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3_600;
    let minutes = (secs % 3_600) / 60;
    if days > 0 {
        format!("{days} 天 {hours} 小时 {minutes} 分钟")
    } else if hours > 0 {
        format!("{hours} 小时 {minutes} 分钟")
    } else {
        format!("{minutes} 分钟")
    }
}

fn cache_hit_pct(hit: i64, read: i64) -> Option<f64> {
    let total = hit.saturating_add(read);
    if total <= 0 {
        None
    } else {
        Some((hit as f64 / total as f64) * 100.0)
    }
}

/// 当前库状态：目录 + pg_stat_database 共享内存快照（按需一次查询，不扫业务表）
#[derive(sqlx::FromRow)]
struct DatabaseInfoRow {
    database_name: String,
    server_version: String,
    started_at_utc: String,
    uptime_secs: i64,
    size_bytes: i64,
    size_pretty: String,
    table_count: i64,
    encoding: String,
    backends: i32,
    max_connections: i32,
    xact_commit: i64,
    xact_rollback: i64,
    blks_hit: i64,
    blks_read: i64,
    deadlocks: i64,
    temp_bytes: i64,
    stats_reset_utc: Option<String>,
}

pub async fn database_info(
    State(state): State<Arc<AppState>>,
) -> AppResult<Json<serde_json::Value>> {
    let row: DatabaseInfoRow = sqlx::query_as(
        "SELECT \
            current_database() AS database_name, \
            current_setting('server_version') AS server_version, \
            to_char(pg_postmaster_start_time() AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS started_at_utc, \
            EXTRACT(EPOCH FROM (now() - pg_postmaster_start_time()))::bigint AS uptime_secs, \
            s.size_bytes, \
            pg_size_pretty(s.size_bytes) AS size_pretty, \
            (SELECT count(*)::bigint \
               FROM pg_catalog.pg_class c \
               JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
              WHERE n.nspname = 'public' AND c.relkind = 'r') AS table_count, \
            pg_encoding_to_char(d.encoding) AS encoding, \
            st.numbackends AS backends, \
            current_setting('max_connections')::int AS max_connections, \
            st.xact_commit::bigint AS xact_commit, \
            st.xact_rollback::bigint AS xact_rollback, \
            st.blks_hit::bigint AS blks_hit, \
            st.blks_read::bigint AS blks_read, \
            st.deadlocks::bigint AS deadlocks, \
            st.temp_bytes::bigint AS temp_bytes, \
            to_char(st.stats_reset AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS stats_reset_utc \
         FROM pg_catalog.pg_database d \
         CROSS JOIN LATERAL (SELECT pg_database_size(current_database()) AS size_bytes) s \
         JOIN pg_catalog.pg_stat_database st ON st.datname = d.datname \
         WHERE d.datname = current_database()",
    )
    .fetch_one(&state.db.pool)
    .await
    .map_err(|e| AppError::Internal(format!("读取数据库状态失败: {e}")))?;

    let cache_hit = cache_hit_pct(row.blks_hit, row.blks_read);
    let process_uptime_secs = crate::services::runtime_info::process_uptime_secs();

    Ok(Json(serde_json::json!({
        "database_name": row.database_name,
        "server_version": row.server_version,
        "started_at_utc": row.started_at_utc,
        "uptime_secs": row.uptime_secs,
        "uptime": format_uptime_zh(row.uptime_secs),
        "size_bytes": row.size_bytes,
        "size_pretty": row.size_pretty,
        "table_count": row.table_count,
        "encoding": row.encoding,
        "backends": row.backends,
        "max_connections": row.max_connections,
        "xact_commit": row.xact_commit,
        "xact_rollback": row.xact_rollback,
        "cache_hit_pct": cache_hit.map(|v| (v * 10.0).round() / 10.0),
        "deadlocks": row.deadlocks,
        "temp_bytes": row.temp_bytes,
        "temp_pretty": bytes_pretty(row.temp_bytes),
        "stats_reset_utc": row.stats_reset_utc,
        "process_started_at_utc": crate::services::runtime_info::process_started_at_utc(),
        "process_uptime_secs": process_uptime_secs,
        "process_uptime": format_uptime_zh(process_uptime_secs),
        "pool_size": state.db.pool.size(),
        "pool_idle": state.db.pool.num_idle(),
    })))
}

fn bytes_pretty(bytes: i64) -> String {
    const UNITS: [&str; 5] = ["B", "kB", "MB", "GB", "TB"];
    let mut n = bytes.max(0) as f64;
    let mut i = 0;
    while n >= 1024.0 && i < UNITS.len() - 1 {
        n /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{} {}", bytes.max(0), UNITS[0])
    } else {
        format!("{n:.1} {}", UNITS[i])
    }
}

const DB_RESET_CONFIRM: &str = "确认清空当前数据";

fn is_db_reset_confirm(phrase: &str) -> bool {
    phrase.trim() == DB_RESET_CONFIRM
}

pub async fn initialize_database(
    State(state): State<Arc<AppState>>,
    Json(body): Json<serde_json::Value>,
) -> AppResult<Json<serde_json::Value>> {
    let phrase = body
        .get("confirm")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if !is_db_reset_confirm(phrase) {
        return Err(AppError::BadRequest(
            "请输入确认文案：确认清空当前数据".to_string(),
        ));
    }

    let rebuild_err = {
        let mut conn = state.db.pool.acquire().await.map_err(|e| {
            AppError::Internal(format!("无法获取数据库连接: {e}"))
        })?;
        let _ = sqlx::query(
            r#"SELECT pg_terminate_backend(pid)
               FROM pg_stat_activity
               WHERE datname = current_database()
                 AND pid <> pg_backend_pid()
                 AND backend_type = 'client backend'"#,
        )
        .execute(&mut *conn)
        .await;
        sqlx::query("DROP SCHEMA IF EXISTS public CASCADE")
            .execute(&mut *conn)
            .await
            .map_err(|e| AppError::Internal(format!("清空数据库失败: {e}")))?;

        let mut rebuild_err = sqlx::query("CREATE SCHEMA public")
            .execute(&mut *conn)
            .await
            .err()
            .map(|e| format!("重建 public schema 失败: {e}"));
        if rebuild_err.is_none() {
            if let Err(e) = sqlx::query("GRANT ALL ON SCHEMA public TO CURRENT_USER")
                .execute(&mut *conn)
                .await
            {
                rebuild_err = Some(format!("授权 schema 失败: {e}"));
            } else {
                let _ = sqlx::query("GRANT ALL ON SCHEMA public TO public")
                    .execute(&mut *conn)
                    .await;
            }
        }
        rebuild_err
    };

    let migrate_err = if rebuild_err.is_none() {
        crate::db::migrations::run_pg(&state.db.pool)
            .await
            .err()
            .map(|e| e.to_string())
    } else {
        rebuild_err
    };

    if migrate_err.is_none() {
        let _ = crate::sync_registration_settings(&state.db, state.config.register_enabled).await;
    }
    state.reset_runtime_after_db_wipe().await;

    if let Some(e) = migrate_err {
        return Err(AppError::Internal(format!(
            "重新初始化表结构失败: {e}"
        )));
    }

    Ok(Json(serde_json::json!({
        "success": true,
        "message": "当前数据库已清空并重建表结构。请重新设置超级管理员，流程与全新安装相同。"
    })))
}

pub async fn backup_database(
    State(state): State<Arc<AppState>>,
) -> AppResult<Json<serde_json::Value>> {
    let parsed = match parse_postgres_url(&state.config.database_url) {
        Some(s) => s,
        None => {
            return Ok(Json(serde_json::json!({
                "success": false,
                "message": "当前数据库连接地址无法解析，无法备份"
            })));
        }
    };

    if parsed.host.starts_with('-')
        || parsed.database.starts_with('-')
        || parsed.username.starts_with('-')
    {
        return Ok(Json(serde_json::json!({
            "success": false,
            "message": "不合法的连接参数，拒绝执行备份"
        })));
    }

    let backup_dir = format!("{}/backups", state.config.data_dir);
    if let Err(e) = tokio::fs::create_dir_all(&backup_dir).await {
        return Ok(Json(serde_json::json!({
            "success": false,
            "message": format!("无法创建备份目录: {}", e)
        })));
    }

    let stamp = chrono::Utc::now().format("%Y%m%d_%H%M%S");
    let output_path = format!("{backup_dir}/postgres_{stamp}.sql");
    let host = parsed.host.clone();
    let port = parsed.port.to_string();
    let username = parsed.username.clone();
    let database = parsed.database.clone();
    let password = parsed.password.clone();
    let sslmode = if parsed.ssl_mode { "require" } else { "disable" };
    let dump_path = output_path.clone();

    let result = tokio::task::spawn_blocking(move || {
        let mut cmd = std::process::Command::new("pg_dump");
        cmd.arg("-h")
            .arg(&host)
            .arg("-p")
            .arg(&port)
            .arg("-U")
            .arg(&username)
            .arg("-d")
            .arg(&database)
            .arg("-f")
            .arg(&dump_path)
            .env("PGSSLMODE", sslmode)
            .env("PGCONNECT_TIMEOUT", "15");
        if !password.is_empty() {
            cmd.env("PGPASSWORD", password);
        }
        cmd.output()
    })
    .await;

    match result {
        Ok(Ok(out)) if out.status.success() => Ok(Json(serde_json::json!({
            "success": true,
            "message": format!("数据库备份成功，保存在 {}", output_path)
        }))),
        Ok(Ok(out)) => {
            let err_str = String::from_utf8_lossy(&out.stderr);
            Ok(Json(serde_json::json!({
                "success": false,
                "message": format!("pg_dump 执行失败: {}", err_str)
            })))
        }
        Ok(Err(e)) => Ok(Json(serde_json::json!({
            "success": false,
            "message": format!("无法启动 pg_dump（需安装 postgresql-client）: {}", e)
        }))),
        Err(e) => Ok(Json(serde_json::json!({
            "success": false,
            "message": format!("备份任务异常: {}", e)
        }))),
    }
}

pub async fn test_storage_connection(
    State(_state): State<Arc<AppState>>,
    Json(settings): Json<StorageSettings>,
) -> AppResult<Json<serde_json::Value>> {
    let tos_config = crate::services::tos::TosConfig {
        access_key: settings.tos_access_key,
        secret_key: settings.tos_secret_key,
        endpoint: settings.tos_endpoint,
        region: settings.tos_region,
        bucket: settings.tos_bucket,
        path_prefix: settings.tos_path_prefix,
        custom_domain: settings.tos_custom_domain,
    };
    match crate::services::tos::test_connection(&tos_config).await {
        Ok(_) => Ok(Json(
            serde_json::json!({"success": true, "message": "连接成功，能正常访问指定的 Bucket"}),
        )),
        Err(e) => Ok(Json(
            serde_json::json!({"success": false, "message": format!("测试失败: {}", e)}),
        )),
    }
}

// ======================== 内部工具函数 ========================

fn postgres_host_for_url(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

fn build_postgres_url(settings: &DatabaseSettings) -> String {
    let ssl_mode = if settings.ssl_mode {
        "require"
    } else {
        "disable"
    };
    let port = if settings.port == 0 {
        5432
    } else {
        settings.port
    };
    let mut url = format!("postgres://{}", urlencoding::encode(&settings.username));
    if !settings.password.is_empty() {
        url.push(':');
        url.push_str(&urlencoding::encode(&settings.password));
    }
    url.push('@');
    url.push_str(&postgres_host_for_url(&settings.host));
    url.push(':');
    url.push_str(&port.to_string());
    url.push('/');
    url.push_str(&urlencoding::encode(&settings.database));
    url.push_str("?sslmode=");
    url.push_str(ssl_mode);
    url
}

fn parse_postgres_url(url: &str) -> Option<DatabaseSettings> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = reqwest::Url::parse(trimmed).ok()?;
    match parsed.scheme() {
        "postgres" | "postgresql" => {}
        _ => return None,
    }
    let host = parsed.host_str()?.to_string();
    let port = parsed.port().unwrap_or(5432);
    let raw_db = parsed.path().trim_start_matches('/');
    if raw_db.is_empty() {
        return None;
    }
    let database = urlencoding::decode(raw_db).ok()?.into_owned();
    let username = urlencoding::decode(parsed.username()).ok()?.into_owned();
    let password = match parsed.password() {
        Some(p) => urlencoding::decode(p).ok()?.into_owned(),
        None => String::new(),
    };
    let ssl_mode = parsed.query_pairs().any(|(k, v)| {
        k == "sslmode" && matches!(v.as_ref(), "require" | "verify-ca" | "verify-full")
    });
    Some(DatabaseSettings {
        db_type: "postgres".to_string(),
        host,
        port,
        database,
        username,
        password,
        ssl_mode,
    })
}

#[cfg(test)]
fn postgres_settings_eq(a: &DatabaseSettings, b: &DatabaseSettings) -> bool {
    let port_a = if a.port == 0 { 5432 } else { a.port };
    let port_b = if b.port == 0 { 5432 } else { b.port };
    a.host.eq_ignore_ascii_case(&b.host)
        && port_a == port_b
        && a.database == b.database
        && a.username == b.username
        && a.password == b.password
        && a.ssl_mode == b.ssl_mode
}

#[cfg(test)]
fn normalize_database_settings(settings: DatabaseSettings) -> Result<DatabaseSettings, String> {
    let mut s = settings;
    if s.db_type.trim().is_empty() {
        s.db_type = "postgres".to_string();
    }
    if s.db_type != "postgres" {
        return Err("仅支持 PostgreSQL".to_string());
    }
    s.host = s.host.trim().to_string();
    s.database = s.database.trim().to_string();
    s.username = s.username.trim().to_string();
    if s.host.is_empty() || s.database.is_empty() || s.username.is_empty() {
        return Err("数据库地址、名称和用户名不能为空".to_string());
    }
    if s.port == 0 {
        s.port = 5432;
    }
    Ok(s)
}

/// 加载全部设置（统一入口）
pub async fn load_all_settings(state: &Arc<AppState>) -> AppResult<AllSettings> {
    let payment_wechat: Option<PaymentWechatSettings> =
        get_setting(state, "payment_wechat", None).await?;
    let payment_alipay: Option<PaymentAlipaySettings> =
        get_setting(state, "payment_alipay", None).await?;
    let payment_stripe: Option<PaymentStripeSettings> =
        get_setting(state, "payment_stripe", None).await?;
    let payment_bonuspay: Option<PaymentBonuspaySettings> =
        get_setting(state, "payment_bonuspay", None).await?;
    let payment_hyperbc: Option<PaymentHyperbcSettings> =
        get_setting(state, "payment_hyperbc", None).await?;
    let payment_allinpay: Option<PaymentAllinpaySettings> =
        get_setting(state, "payment_allinpay", None).await?;
    let gateway = PaymentGatewayEnableFlags {
        wechat: payment_wechat.as_ref().map_or(false, |p| p.enabled),
        alipay: payment_alipay.as_ref().map_or(false, |p| p.enabled),
        stripe: payment_stripe.as_ref().map_or(false, |p| p.enabled),
        bonuspay: payment_bonuspay.as_ref().map_or(false, |p| p.enabled),
        hyperbc: payment_hyperbc.as_ref().map_or(false, |p| p.enabled),
        allinpay: payment_allinpay.as_ref().map_or(false, |p| p.enabled),
    };

    Ok(AllSettings {
        site: get_setting(state, "site_settings", default_site_settings()).await?,
        currency: get_setting(state, "currency_settings", default_currency_settings()).await?,
        login: get_setting(state, "login_settings", default_login_settings()).await?,
        registration: get_setting(
            state,
            "registration_settings",
            default_registration_settings(),
        )
        .await?,
        smtp: get_setting(state, "smtp_settings", default_smtp_settings()).await?,
        sms: get_setting(state, "sms_settings", None).await?,
        marketing: get_setting(state, "marketing_settings", default_marketing_settings()).await?,
        database: {
            let stored =
                get_setting(state, "database_settings", default_database_settings()).await?;
            // 页面必须展示正在使用的连接（DATABASE_URL / data/.database_url），而不是从未保存过的默认值
            parse_postgres_url(&state.config.database_url).unwrap_or(stored)
        },
        payment_wechat,
        payment_alipay,
        payment_stripe,
        payment_bonuspay,
        payment_hyperbc,
        payment_allinpay,
        payment_channels_ui: Some(merge_payment_channels_ui(
            get_setting(state, "payment_channels_ui", None).await?,
            &gateway,
        )),
        google_oauth: get_setting(state, "google_oauth", None).await?,
        wechat_oauth: get_setting(state, "wechat_oauth", None).await?,
        agreement: get_setting(state, "agreement_settings", default_agreement_settings()).await?,
        storage: get_setting(state, "storage_settings", None).await?,
        menu_config: Some(
            get_setting(
                state,
                "menu_config_settings",
                default_menu_config_settings(),
            )
            .await?,
        ),
        notification: get_setting(state, "notification_settings", Default::default()).await?,
        relay: get_setting(state, "relay_settings", default_relay_settings()).await?,
        server_timezone: None,
        server_time: None,
    })
}

async fn get_setting<T: serde::de::DeserializeOwned + Clone>(
    state: &Arc<AppState>,
    key: &str,
    default: T,
) -> AppResult<T> {
    let val: Option<String> = sqlx::query_scalar(
        &state
            .db
            .format_query("SELECT value FROM settings WHERE key = ?"),
    )
    .bind(key)
    .fetch_optional(&state.db.pool)
    .await?;
    if let Some(v) = val {
        Ok(serde_json::from_str(&v).unwrap_or(default))
    } else {
        Ok(default)
    }
}

async fn save_setting<T: serde::Serialize>(
    state: &Arc<AppState>,
    key: &str,
    value: &T,
) -> AppResult<()> {
    let val = serde_json::to_string(value).unwrap_or_default();
    sqlx::query(&state.db.format_query(
        "INSERT INTO settings (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = EXCLUDED.value"
    ))
    .bind(key)
    .bind(val)
    .execute(&state.db.pool)
    .await?;
    Ok(())
}

fn merge_json(old: &mut serde_json::Value, new: &serde_json::Value) {
    if let (Some(old_obj), Some(new_obj)) = (old.as_object_mut(), new.as_object()) {
        for (k, v) in new_obj {
            if v.is_object() {
                if !old_obj.contains_key(k) {
                    old_obj.insert(k.clone(), serde_json::json!({}));
                }
                merge_json(old_obj.get_mut(k).unwrap(), v);
            } else {
                old_obj.insert(k.clone(), v.clone());
            }
        }
    } else {
        *old = new.clone();
    }
}

/// 内存合并配置补丁（不落库），用于跨配置校验
fn merge_patch<T: serde::de::DeserializeOwned + serde::Serialize>(
    current: &T,
    patch: &serde_json::Value,
) -> AppResult<T> {
    let mut cur = serde_json::to_value(current)
        .map_err(|e| AppError::BadRequest(format!("配置序列化失败: {}", e)))?;
    merge_json(&mut cur, patch);
    serde_json::from_value(cur)
        .map_err(|e| AppError::BadRequest(format!("配置合并后数据格式错误: {}", e)))
}

async fn merge_and_save_setting<T: serde::de::DeserializeOwned + serde::Serialize + Clone>(
    state: &Arc<AppState>,
    key: &str,
    new_val_json: &serde_json::Value,
    default_val: T,
) -> AppResult<T> {
    let mut current_json = if let Ok(Some(v)) = sqlx::query_scalar::<_, String>(
        &state
            .db
            .format_query("SELECT value FROM settings WHERE key = ?"),
    )
    .bind(key)
    .fetch_optional(&state.db.pool)
    .await
    {
        serde_json::from_str(&v).unwrap_or_else(|_| serde_json::to_value(&default_val).unwrap())
    } else {
        serde_json::to_value(&default_val).unwrap()
    };

    merge_json(&mut current_json, new_val_json);

    let final_struct: T = serde_json::from_value(current_json)
        .map_err(|e| AppError::BadRequest(format!("配置合并后数据格式错误: {}", e)))?;
    save_setting(state, key, &final_struct).await?;
    Ok(final_struct)
}

// ======================== 默认值函数 ========================

/// 首次安装初始化管理员时，只写入站点默认业务时区（timedisplay）。
/// 不改 timesystem：进程 TZ、数据库 TIME ZONE、`server_timezone` 仍固定 UTC。
pub async fn apply_initial_site_timezone(
    state: &Arc<AppState>,
    timezone: Option<&str>,
) -> AppResult<()> {
    let Some(name) = timezone.and_then(crate::time_system::try_iana_timezone_name) else {
        return Ok(());
    };
    let patch = serde_json::json!({ "default_timezone": name });
    let saved =
        merge_and_save_setting(state, "site_settings", &patch, default_site_settings()).await?;
    crate::relay::relay_settings::put_cached_site_timezone(saved.default_timezone);
    tracing::info!("Initial site default timezone set to {name}");
    Ok(())
}

pub fn default_site_settings() -> SiteSettings {
    SiteSettings {
        name: "Tkeapi".to_string(),
        title: "Tkeapi - LLM API Gateway".to_string(),
        keywords: "LLM, API, Gateway, Rust".to_string(),
        description: "Next-gen LLM API Distribution & Management Platform".to_string(),
        favicon: String::new(),
        logo: String::new(),
        logo_title_url: String::new(),
        login_title: String::new(),
        login_title_url: String::new(),
        login_subtitle: String::new(),
        enable_multilingual: true,
        supported_languages: vec!["zh".to_string(), "en".to_string()],
        default_language: "zh".to_string(),
        default_timezone: iana_time_zone::get_timezone()
            .unwrap_or_else(|_| crate::time_system::DEFAULT_TIMEDISPLAY.to_string()),
        show_timezone: true,
        enable_theme_toggle: true,
        default_theme: "dark".to_string(),
        copyright: "© 2026 TkeAPI. All rights reserved.".to_string(),
        admin_path: "admin1688".to_string(),
        login_style: "split".to_string(),
        login_quote: String::new(),
        ip_blacklist_enabled: false,
        ip_blacklist: Vec::new(),
    }
}

pub fn default_relay_settings() -> RelaySettings {
    RelaySettings::default()
}

pub fn default_currency_settings() -> CurrencySettings {
    CurrencySettings {
        default_currency: "CNY".to_string(),
        currency_symbol: "¥".to_string(),
        currency_unit: "元".to_string(),
        token_ratio: 1.0,
        auxiliary_currencies: vec![],
        quick_amounts: vec![20.0, 50.0, 100.0, 500.0, 1000.0, 5000.0],
        min_recharge_amount: 5.0,
    }
}

pub async fn get_currency_settings(state: &crate::AppState) -> CurrencySettings {
    sqlx::query_scalar(
        &state
            .db
            .format_query("SELECT value FROM settings WHERE key = 'currency_settings'"),
    )
    .fetch_optional(&state.db.pool)
    .await
    .ok()
    .flatten()
    .and_then(|v: String| serde_json::from_str::<CurrencySettings>(&v).ok())
    .unwrap_or_else(default_currency_settings)
}

pub fn default_login_settings() -> LoginSettings {
    LoginSettings {
        enable_username_login: true,
        enable_mobile_login: false,
        enable_email_login: false,
        enable_wechat_login: false,
        enable_google_login: false,
    }
}

pub fn default_registration_settings() -> RegistrationSettings {
    RegistrationSettings {
        enable_username_registration: true,
        enable_email_registration: false,
        enable_mobile_registration: false,
        enable_password_recovery: false,
        ip_rate_limit_enabled: false,
        ip_daily_limit: 6,
        email_validation_strict: false,
        email_whitelist_enabled: false,
        email_whitelist: vec![
            "qq.com".to_string(),
            "163.com".to_string(),
            "outlook.com".to_string(),
            "aliyun.com".to_string(),
            "foxmail.com".to_string(),
        ],
        require_bind_mobile: false,
        require_bind_email: false,
        bind_enforcement: "all".to_string(),
        enable_user_kyc: false,
    }
}

pub fn default_smtp_settings() -> SMTPSettings {
    SMTPSettings {
        host: "smtp.example.com".to_string(),
        port: 465,
        username: "".to_string(),
        password: "".to_string(),
        from_address: "noreply@example.com".to_string(),
        from_name: "Tkeapi".to_string(),
    }
}

pub fn default_sms_settings() -> SmsSettings {
    SmsSettings::default()
}

pub fn default_marketing_settings() -> MarketingSettings {
    MarketingSettings {
        enable_registration_gift: false,
        enable_redemption: false,
        gift_mode: "fixed".to_string(),
        fixed_amount: 0.0,
        min_amount: 0.0,
        max_amount: 0.0,
    }
}

pub fn default_database_settings() -> DatabaseSettings {
    DatabaseSettings {
        db_type: "postgres".to_string(),
        host: "localhost".to_string(),
        port: 5432,
        database: "postgres".to_string(),
        username: "postgres".to_string(),
        password: "postgres".to_string(),
        ssl_mode: false,
    }
}

pub fn default_agreement_settings() -> AgreementSettings {
    AgreementSettings {
        tos_mode: "link".to_string(),
        tos_mode_en: "link".to_string(),
        tos_content: "".to_string(),
        tos_content_en: "".to_string(),
        tos_link: "".to_string(),
        tos_link_en: "".to_string(),
        privacy_mode: "link".to_string(),
        privacy_mode_en: "link".to_string(),
        privacy_content: "".to_string(),
        privacy_content_en: "".to_string(),
        privacy_link: "".to_string(),
        privacy_link_en: "".to_string(),
        tos_enabled: false,
        privacy_enabled: false,
    }
}

async fn collect_runtime(version: &str) -> serde_json::Value {
    let version = version.to_string();
    let version_fb = version.clone();
    tokio::task::spawn_blocking(move || crate::services::runtime_info::collect(&version))
        .await
        .unwrap_or_else(|_| crate::services::runtime_info::fallback(&version_fb))
}

pub async fn system_about() -> AppResult<Json<serde_json::Value>> {
    let version = env!("CARGO_PKG_VERSION").to_string();
    let runtime = collect_runtime(&version).await;
    Ok(Json(serde_json::json!({
        "success": true,
        "runtime": runtime,
        "is_open_source": cfg!(not(feature = "commercial_plugins")),
    })))
}

pub fn default_menu_config_settings() -> crate::models::MenuConfigSettings {
    crate::models::MenuConfigSettings {
        items: vec![
            crate::models::MenuItemConfig {
                key: "/dashboard".to_string(),
                label_zh: "系统概览".to_string(),
                label_en: "Dashboard".to_string(),
                icon: "DashboardOutlined".to_string(),
                enabled: true,
                sort_order: 1,
                allowed_levels: "all".to_string(),
            },
            crate::models::MenuItemConfig {
                key: "/playground".to_string(),
                label_zh: "创作中心".to_string(),
                label_en: "Playground".to_string(),
                icon: "ExperimentOutlined".to_string(),
                enabled: true,
                sort_order: 2,
                allowed_levels: "all".to_string(),
            },
            crate::models::MenuItemConfig {
                key: "/playground-2026".to_string(),
                label_zh: "创作中心2026".to_string(),
                label_en: "Playground 2026".to_string(),
                icon: "ExperimentOutlined".to_string(),
                enabled: true,
                sort_order: 3,
                allowed_levels: "all".to_string(),
            },
            crate::models::MenuItemConfig {
                key: "/docs".to_string(),
                label_zh: "中继接口".to_string(),
                label_en: "Relay API".to_string(),
                icon: "RocketOutlined".to_string(),
                enabled: true,
                sort_order: 4,
                allowed_levels: "all".to_string(),
            },
            crate::models::MenuItemConfig {
                key: "/tokens".to_string(),
                label_zh: "令牌管理".to_string(),
                label_en: "Tokens".to_string(),
                icon: "KeyOutlined".to_string(),
                enabled: true,
                sort_order: 5,
                allowed_levels: "all".to_string(),
            },
            crate::models::MenuItemConfig {
                key: "/logs".to_string(),
                label_zh: "调用日志".to_string(),
                label_en: "Logs".to_string(),
                icon: "HistoryOutlined".to_string(),
                enabled: true,
                sort_order: 6,
                allowed_levels: "all".to_string(),
            },
            crate::models::MenuItemConfig {
                key: "/task-logs".to_string(),
                label_zh: "任务日志".to_string(),
                label_en: "Task Logs".to_string(),
                icon: "ScheduleOutlined".to_string(),
                enabled: true,
                sort_order: 7,
                allowed_levels: "all".to_string(),
            },
            crate::models::MenuItemConfig {
                key: "/assets".to_string(),
                label_zh: "资产充值".to_string(),
                label_en: "Assets".to_string(),
                icon: "PictureOutlined".to_string(),
                enabled: true,
                sort_order: 8,
                allowed_levels: "all".to_string(),
            },
            crate::models::MenuItemConfig {
                key: "/assets-intl".to_string(),
                label_zh: "国际充值".to_string(),
                label_en: "Assets Intl".to_string(),
                icon: "FolderOpenOutlined".to_string(),
                enabled: true,
                sort_order: 9,
                allowed_levels: "all".to_string(),
            },
            crate::models::MenuItemConfig {
                key: "/advanced-marketing".to_string(),
                label_zh: "高级推广".to_string(),
                label_en: "Advanced Marketing".to_string(),
                icon: "TeamOutlined".to_string(),
                enabled: true,
                sort_order: 10,
                allowed_levels: "all".to_string(),
            },
            crate::models::MenuItemConfig {
                key: "/wallet".to_string(),
                label_zh: "我的钱包".to_string(),
                label_en: "Wallet".to_string(),
                icon: "WalletOutlined".to_string(),
                enabled: true,
                sort_order: 11,
                allowed_levels: "all".to_string(),
            },
            crate::models::MenuItemConfig {
                key: "/profile".to_string(),
                label_zh: "个人中心".to_string(),
                label_en: "Profile".to_string(),
                icon: "UserOutlined".to_string(),
                enabled: true,
                sort_order: 12,
                allowed_levels: "all".to_string(),
            },
        ],
    }
}

#[derive(Debug, sqlx::FromRow)]
pub struct LogRepairItem {
    pub id: i64,
    pub log_id: Option<String>,
    pub user_id: String,
    pub channel_id: Option<i64>,
    pub token_id: Option<i64>,
    pub channel_config_id: Option<i32>,
    pub cost: f64,
    pub pre_deduct_gift: f64,
    pub response_content: String,
}

struct UserRefundDetail {
    balance_refund: f64,
    gift_refund: f64,
}

struct TokenRefundDetail {
    cost_refund: f64,
    user_id: String,
}

struct ChannelRefundDetail {
    cost_refund: f64,
}

struct ConfigRefundDetail {
    cost_refund: f64,
}

struct LogUpdateDetail {
    id: i64,
    error_msg: String,
    billing_detail: String,
}

#[derive(serde::Serialize)]
struct LogRepairDetail {
    pub id: i64,
    pub log_id: Option<String>,
    pub user_id: String,
    pub refund_balance: f64,
    pub refund_gift: f64,
    pub error_message: String,
}

/// 管理员专属接口 — 一键扫描并退款历史 200 状态码但上游实质报错的图片/视频请求日志
pub async fn repair_failed_logs(
    State(state): State<Arc<AppState>>,
) -> AppResult<Json<serde_json::Value>> {
    use std::collections::{HashMap, HashSet};

    // 1. 查询所有可能出问题的历史记录（status_code = 200 且 cost > 0.0，且 response_content 不为空，且计费明细含“冻结”）
    // 精确查询包含主键 id 以实现高速行锁定位，排除潜在反序列化字段类型差异
    let rows: Vec<LogRepairItem> = sqlx::query_as(
        &state.db.format_query(
            "SELECT id, log_id, user_id, channel_id, token_id, channel_config_id, cost, pre_deduct_gift, response_content \
             FROM logs \
             WHERE status_code = 200 AND cost > 0.0 AND is_completed = 1 AND response_content IS NOT NULL AND billing_detail LIKE '%冻结%' \
             ORDER BY created_at DESC LIMIT 5000"
        )
    )
    .fetch_all(&state.db.pool)
    .await?;

    let mut potential_log_ids = Vec::new();
    let mut candidates = Vec::new();

    for row in rows {
        // 解析 response_content
        let resp_json: serde_json::Value = match serde_json::from_str(&row.response_content) {
            Ok(j) => j,
            Err(_) => continue,
        };

        // 精准判定是否是上游业务报错
        if crate::relay::response_formatter::is_upstream_error_response(&resp_json) {
            potential_log_ids.push(row.id);
            candidates.push((row, resp_json));
        }
    }

    if potential_log_ids.is_empty() {
        return Ok(Json(serde_json::json!({
            "success": true,
            "repaired_count": 0,
            "refunded_balance": 0.0,
            "refunded_gift_balance": 0.0,
        })));
    }

    // Resolve period settings before acquiring any ledger or wallet locks.
    let site_tz = crate::relay::relay_settings::get_cached_site_timezone(&state.db).await;
    let mut user_zones = HashMap::new();
    for (row, _) in &candidates {
        if row.token_id.is_some() && !user_zones.contains_key(&row.user_id) {
            let zone = crate::api::date_helper::resolve_user_timedisplay_name(
                &state.db, &row.user_id, &site_tz,
            ).await;
            user_zones.insert(row.user_id.clone(), zone);
        }
    }
    // 启动大事务，确保本次数据订正操作的绝对完整性
    let mut tx = state.db.pool.begin().await?;

    // 【第一步】行级排他锁，锁住选中的这一批 logs 记录，进行防并发、防二次重复退款的校验
    let locked_logs: Vec<(i64, f64, i32)> = sqlx::query_as(
        &state
            .db
            .format_query("SELECT id, cost, status_code FROM logs WHERE id = ANY(?) ORDER BY id FOR UPDATE"),
    )
    .bind(&potential_log_ids)
    .fetch_all(&mut *tx)
    .await?;

    // 筛选出尚未被其他事务订正过的有效日志集合 (status_code == 200)
    let valid_log_ids: HashSet<i64> = locked_logs
        .into_iter()
        .filter(|(_, cost, status_code)| *status_code == 200 && *cost > 0.0)
        .map(|(id, _, _)| id)
        .collect();

    // 【第二步】进行多大表数据退款及用额回滚的合并聚合
    let mut final_user_refunds: HashMap<String, UserRefundDetail> = HashMap::new();
    let mut final_token_refunds: HashMap<i64, TokenRefundDetail> = HashMap::new();
    let mut final_channel_refunds: HashMap<i64, ChannelRefundDetail> = HashMap::new();
    let mut final_config_refunds: HashMap<i64, ConfigRefundDetail> = HashMap::new();
    let mut final_log_updates: Vec<LogUpdateDetail> = Vec::new();
    let mut details = Vec::new();

    let mut repaired_count = 0;
    let mut total_refund_balance = 0.0;
    let mut total_refund_gift = 0.0;

    for (row, resp_json) in candidates {
        if !valid_log_ids.contains(&row.id) {
            continue;
        }

        let error_msg = crate::relay::response_formatter::extract_error_message(&resp_json);
        let billing_detail = format!("历史数据自动订正退款，原始错误: {}", error_msg);
        let balance_refund = row.cost - row.pre_deduct_gift;
        let gift_refund = row.pre_deduct_gift;

        // 聚合用户退款
        let user_entry =
            final_user_refunds
                .entry(row.user_id.clone())
                .or_insert(UserRefundDetail {
                    balance_refund: 0.0,
                    gift_refund: 0.0,
                });
        user_entry.balance_refund += balance_refund;
        user_entry.gift_refund += gift_refund;

        // 聚合令牌额度回滚
        if let Some(token_id) = row.token_id {
            let token_entry = final_token_refunds
                .entry(token_id)
                .or_insert(TokenRefundDetail {
                    cost_refund: 0.0,
                    user_id: row.user_id.clone(),
                });
            token_entry.cost_refund += row.cost;
        }

        // 聚合渠道额度回滚
        if let Some(channel_id) = row.channel_id {
            let channel_entry = final_channel_refunds
                .entry(channel_id)
                .or_insert(ChannelRefundDetail { cost_refund: 0.0 });
            channel_entry.cost_refund += row.cost;
        }

        // 聚合上游预设额度回滚（与主退款路径 refund_config 对齐）
        if let Some(cfg_id) = row.channel_config_id {
            if cfg_id > 0 {
                let config_entry = final_config_refunds
                    .entry(cfg_id as i64)
                    .or_insert(ConfigRefundDetail { cost_refund: 0.0 });
                config_entry.cost_refund += row.cost;
            }
        }

        final_log_updates.push(LogUpdateDetail {
            id: row.id,
            error_msg: error_msg.clone(),
            billing_detail,
        });

        details.push(LogRepairDetail {
            id: row.id,
            log_id: row.log_id.clone(),
            user_id: row.user_id.clone(),
            refund_balance: balance_refund,
            refund_gift: gift_refund,
            error_message: error_msg,
        });

        repaired_count += 1;
        total_refund_balance += balance_refund;
        total_refund_gift += gift_refund;
    }

    // 若锁校验后发现已无可订正的日志（代表全是重复请求），则立刻安全回滚并放行
    if repaired_count == 0 {
        let _ = tx.rollback().await;
        return Ok(Json(serde_json::json!({
            "success": true,
            "repaired_count": 0,
            "refunded_balance": 0.0,
            "refunded_gift_balance": 0.0,
        })));
    }

    // 【第三步】按 user_id 排序后，直接依次合并更新用户钱包与用额用量（利用 UPDATE 隐式行锁防并发死锁）
    let mut sorted_user_ids: Vec<String> = final_user_refunds.keys().cloned().collect();
    sorted_user_ids.sort();

    for user_id in sorted_user_ids {
        if let Some(refund) = final_user_refunds.get(&user_id) {
            sqlx::query(&state.db.format_query(
                "UPDATE users SET \
                       balance = balance + ?, \
                       gift_balance = gift_balance + ?, \
                       used_quota = used_quota - ?, \
                       gift_used_quota = gift_used_quota - ?, \
                       updated_at = CURRENT_TIMESTAMP \
                     WHERE id = ?",
            ))
            .bind(refund.balance_refund)
            .bind(refund.gift_refund)
            .bind(refund.balance_refund)
            .bind(refund.gift_refund)
            .bind(&user_id)
            .execute(&mut *tx)
            .await?;
        }
    }

    // 【第四步】按 token_id 排序后合并退回令牌额度（总额 + 当期日/周/月；按令牌所属用户 timedisplay）
    let mut sorted_token_ids: Vec<i64> = final_token_refunds.keys().cloned().collect();
    sorted_token_ids.sort();

    for token_id in sorted_token_ids {
        if let Some(refund) = final_token_refunds.get(&token_id) {
            let user_td = user_zones.get(&refund.user_id).ok_or(sqlx::Error::RowNotFound)?;
            crate::relay::token_quota::refund(
                &state.db,
                &mut tx,
                token_id,
                refund.cost_refund,
                user_td,
            )
            .await?;
        }
    }

    // 【第五步】按 channel_id 排序后，直接依次合并更新渠道已用额度（利用 UPDATE 隐式行锁防死锁）
    let mut sorted_channel_ids: Vec<i64> = final_channel_refunds.keys().cloned().collect();
    sorted_channel_ids.sort();
    for channel_id in sorted_channel_ids {
        if let Some(refund) = final_channel_refunds.get(&channel_id) {
            crate::relay::channel_quota::refund_channel(
                &state.db,
                &mut tx,
                channel_id,
                refund.cost_refund,
                &site_tz,
            )
            .await?;
        }
    }

    // 【第五步 b】按 channel_config_id 排序后退回上游预设额度（与 execute_refund_tx 对齐）
    let mut sorted_config_ids: Vec<i64> = final_config_refunds.keys().cloned().collect();
    sorted_config_ids.sort();
    for config_id in sorted_config_ids {
        if let Some(refund) = final_config_refunds.get(&config_id) {
            crate::relay::channel_quota::refund_config(
                &state.db,
                &mut tx,
                config_id,
                refund.cost_refund,
                &site_tz,
            )
            .await?;
        }
    }

    // 【第六步】逐一更新对应日志的费用（清零）、状态（400 失败）及订正说明
    for update in final_log_updates {
        sqlx::query(
            &state.db.format_query(
                "UPDATE logs SET cost = 0.0, pre_deduct_gift = 0.0, status_code = 400, error_message = ?, billing_detail = ? WHERE id = ?"
            )
        )
        .bind(&update.error_msg)
        .bind(&update.billing_detail)
        .bind(update.id)
        .execute(&mut *tx)
        .await?;
    }

    // 提交全局事务
    tx.commit().await?;

    Ok(Json(serde_json::json!({
        "success": true,
        "repaired_count": repaired_count,
        "refunded_balance": total_refund_balance,
        "refunded_gift_balance": total_refund_gift,
        "details": details,
    })))
}

#[cfg(test)]
mod postgres_url_tests {
    use super::*;

    fn sample() -> DatabaseSettings {
        DatabaseSettings {
            db_type: "postgres".to_string(),
            host: "postgres".to_string(),
            port: 5432,
            database: "tokensapi".to_string(),
            username: "tokensapi".to_string(),
            password: "tokensapi".to_string(),
            ssl_mode: false,
        }
    }

    #[test]
    fn parse_docker_compose_url() {
        let parsed = parse_postgres_url(
            "postgres://tokensapi:tokensapi@postgres:5432/tokensapi",
        )
        .expect("parse");
        assert!(postgres_settings_eq(&parsed, &sample()));
        assert!(!parsed.ssl_mode);
    }

    #[test]
    fn missing_sslmode_equals_disable() {
        let a = parse_postgres_url("postgres://tokensapi:tokensapi@postgres:5432/tokensapi")
            .unwrap();
        let b = parse_postgres_url(
            "postgres://tokensapi:tokensapi@postgres:5432/tokensapi?sslmode=disable",
        )
        .unwrap();
        assert!(postgres_settings_eq(&a, &b));
    }

    #[test]
    fn build_roundtrip_and_special_password() {
        let mut s = sample();
        s.password = "p@ss:word/加".to_string();
        s.ssl_mode = true;
        let url = build_postgres_url(&s);
        let parsed = parse_postgres_url(&url).expect("roundtrip");
        assert!(postgres_settings_eq(&s, &parsed));
        assert!(url.contains("sslmode=require"));
    }

    #[test]
    fn ipv6_host_roundtrip() {
        let mut s = sample();
        s.host = "::1".to_string();
        let url = build_postgres_url(&s);
        assert!(url.contains("[::1]"));
        let parsed = parse_postgres_url(&url).expect("ipv6");
        assert_eq!(parsed.host, "::1");
    }

    #[test]
    fn localhost_is_not_docker_postgres() {
        let docker = sample();
        let local = DatabaseSettings {
            host: "localhost".to_string(),
            database: "postgres".to_string(),
            username: "postgres".to_string(),
            password: "postgres".to_string(),
            ..sample()
        };
        assert!(!postgres_settings_eq(&docker, &local));
    }

    #[test]
    fn normalize_fills_defaults() {
        let s = normalize_database_settings(DatabaseSettings {
            db_type: String::new(),
            host: "  postgres  ".to_string(),
            port: 0,
            database: "tokensapi".to_string(),
            username: "tokensapi".to_string(),
            password: String::new(),
            ssl_mode: false,
        })
        .expect("ok");
        assert_eq!(s.db_type, "postgres");
        assert_eq!(s.host, "postgres");
        assert_eq!(s.port, 5432);
    }

    #[test]
    fn reset_confirm_requires_exact_phrase() {
        assert!(is_db_reset_confirm("确认清空当前数据"));
        assert!(is_db_reset_confirm("  确认清空当前数据  "));
        assert!(!is_db_reset_confirm("确认清空"));
        assert!(!is_db_reset_confirm(""));
    }

    #[test]
    fn format_uptime_zh_parts() {
        assert_eq!(format_uptime_zh(0), "0 分钟");
        assert_eq!(format_uptime_zh(125), "2 分钟");
        assert_eq!(format_uptime_zh(3700), "1 小时 1 分钟");
        assert_eq!(format_uptime_zh(90_061), "1 天 1 小时 1 分钟");
    }

    #[test]
    fn cache_hit_pct_from_shared_counters() {
        assert_eq!(cache_hit_pct(0, 0), None);
        assert_eq!(
            cache_hit_pct(99, 1).map(|v| (v * 10.0).round() / 10.0),
            Some(99.0)
        );
        assert_eq!(
            cache_hit_pct(1, 1).map(|v| (v * 10.0).round() / 10.0),
            Some(50.0)
        );
    }

    #[test]
    fn bytes_pretty_scales_units() {
        assert_eq!(bytes_pretty(0), "0 B");
        assert_eq!(bytes_pretty(512), "512 B");
        assert_eq!(bytes_pretty(1536), "1.5 kB");
    }
}

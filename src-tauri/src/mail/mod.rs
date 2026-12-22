//! Mail reminders and the email-based semi-structured entry API.
//!
//! Modules:
//! - `mime`: MIME/RFC 2047 decoding and attachment extraction (pure, no DB).
//! - `protocol`: `[BF1]` subject/body/CSV/JSON parsing into raw records (pure, no DB).
//! - `transport`: native TLS SMTP/IMAP client (rustls), including IMAP ID support.
//! - reminder/config/sync orchestration lives in this module and its submodules.

pub mod map;
pub mod mime;
pub mod protocol;
pub mod reminder;
pub mod secret;
pub mod task;
pub mod transport;

use std::path::Path;

use chrono::{Duration, Local, NaiveDate};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::db;
use crate::domain::{AppError, Res};
use crate::mail::map::MappedItem;
use crate::mail::mime::ParsedMail;
use crate::mail::protocol::{parse_payload, parse_subject, SubjectInfo};
use crate::mail::reminder::TickOutcome;
use crate::mail::transport::{send_mail, ImapSession, TransportConfig};

const DEFAULT_REMINDER_TIME: &str = "21:00";
const DEFAULT_REMINDER_TAG: &str = "未分类";
const INITIAL_SYNC_DAYS: i64 = 7;
const MAX_CANDIDATES_PER_SYNC: usize = 300;
const MAX_ERRORS_CHARS: usize = 8000;

// ---------------------------------------------------------------------------
// Public views / commands
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailSettingsInput {
    pub address: String,
    pub login: String,
    #[serde(default)]
    pub password: Option<String>,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub smtp_security: String,
    pub imap_host: String,
    pub imap_port: u16,
    pub imap_security: String,
    pub allowed_senders: String,
    pub token: String,
    pub reminder_enabled: bool,
    pub reminder_time: String,
    pub reminder_account: String,
    pub reminder_pool: String,
    pub reminder_tag: String,
    pub reminder_catchup: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MailReminderView {
    pub date: String,
    pub kind: String,
    pub status: String,
    pub attempts: i64,
    pub last_attempt_at: Option<String>,
    pub sent_at: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MailMessageView {
    pub id: i64,
    pub subject: String,
    pub from_addr: String,
    pub sent_at: Option<String>,
    pub status: String,
    pub error: Option<String>,
    pub item_count: i64,
    pub fetched_at: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MailStatusView {
    pub configured: bool,
    pub password_set: bool,
    pub address: String,
    pub login: String,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub smtp_security: String,
    pub imap_host: String,
    pub imap_port: u16,
    pub imap_security: String,
    pub allowed_senders: String,
    pub token: String,
    pub reminder_enabled: bool,
    pub reminder_time: String,
    pub reminder_account: String,
    pub reminder_pool: String,
    pub reminder_tag: String,
    pub reminder_catchup: bool,
    pub background_installed: bool,
    pub reminder_since: Option<String>,
    pub last_worker_at: Option<String>,
    pub last_worker_error: Option<String>,
    pub last_sync_at: Option<String>,
    pub last_sync_error: Option<String>,
    pub pending_count: i64,
    pub reminders: Vec<MailReminderView>,
    pub messages: Vec<MailMessageView>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MailItemView {
    pub id: String,
    pub kind: String,
    pub tag: String,
    pub payload: Value,
    pub sent_at: Option<String>,
    pub subject: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MailSyncMessageView {
    pub subject: String,
    pub sent_at: Option<String>,
    pub status: String,
    pub item_count: i64,
    pub error: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MailSyncResult {
    pub scanned: i64,
    pub matched: i64,
    pub messages: Vec<MailSyncMessageView>,
    pub items: Vec<MailItemView>,
    pub error: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MailBackgroundResult {
    pub installed: bool,
    pub message: String,
}

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

fn setting(conn: &Connection, key: &str, default: &str) -> Res<String> {
    Ok(db::get_setting(conn, key)?
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_string()))
}

fn setting_bool(conn: &Connection, key: &str, default: bool) -> Res<bool> {
    Ok(match db::get_setting(conn, key)? {
        Some(v) => {
            let v = v.trim().to_ascii_lowercase();
            if v == "1" || v == "true" || v == "yes" {
                true
            } else if v == "0" || v == "false" || v == "no" {
                false
            } else {
                default
            }
        }
        None => default,
    })
}

fn parse_port(raw: &str, default: u16) -> u16 {
    raw.trim()
        .parse::<u16>()
        .ok()
        .filter(|p| *p > 0)
        .unwrap_or(default)
}

fn normalize_security(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "ssl" | "tls" => Some("ssl"),
        "starttls" => Some("starttls"),
        "none" | "plain" => Some("none"),
        _ => None,
    }
}

fn parse_hhmm(raw: &str) -> Option<(u32, u32)> {
    let mut it = raw.trim().split(':');
    let h: u32 = it.next()?.parse().ok()?;
    let m: u32 = it.next()?.parse().ok()?;
    if it.next().is_some() || h > 23 || m > 59 {
        return None;
    }
    Some((h, m))
}

fn validate_email(raw: &str) -> Result<String, String> {
    let a = raw.trim().to_ascii_lowercase();
    if a.is_empty() || a.len() > 254 {
        return Err("邮箱地址无效".into());
    }
    if a.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("邮箱地址不能包含空白或控制字符".into());
    }
    let mut parts = a.split('@');
    let local = parts.next().unwrap_or("");
    let domain = parts.next().unwrap_or("");
    if local.is_empty()
        || domain.is_empty()
        || parts.next().is_some()
        || domain.starts_with('.')
        || domain.ends_with('.')
        || !domain.contains('.')
        || domain.contains("..")
    {
        return Err(format!("邮箱地址无效：{raw}"));
    }
    Ok(a)
}

/// Extract a bare address from `Name <addr>` / `addr`; display names are ignored.
fn extract_addr(raw: &str) -> String {
    let s = raw.trim();
    if let (Some(start), Some(end)) = (s.rfind('<'), s.rfind('>')) {
        if end > start {
            return s[start + 1..end].trim().to_string();
        }
    }
    s.to_string()
}

fn normalize_senders(raw: &str) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for part in raw.split([',', ';', '\n', '，', '；']) {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        let addr = validate_email(&extract_addr(p))?;
        if !out.contains(&addr) {
            out.push(addr);
        }
    }
    Ok(out)
}

fn validate_host(raw: &str) -> Result<String, String> {
    let h = raw.trim();
    if h.is_empty() || h.len() > 253 {
        return Err("服务器地址不能为空".into());
    }
    if h.chars()
        .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '/' | '@' | '?' | '#'))
    {
        return Err(format!("服务器地址格式无效：{raw}"));
    }
    Ok(h.to_string())
}

fn validate_token(raw: &str) -> Result<String, String> {
    let t = raw.trim();
    if t.is_empty() {
        return Ok(String::new());
    }
    if t.len() > 64
        || !t
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err("验证 token 只能包含字母、数字、下划线和短横线（最多 64 个字符）".into());
    }
    Ok(t.to_string())
}

fn clean_one_line(raw: &str) -> String {
    raw.trim().replace(['\r', '\n'], " ")
}

#[derive(Debug, Clone)]
struct StoredConfig {
    address: String,
    login: String,
    smtp_host: String,
    smtp_port: u16,
    smtp_security: String,
    imap_host: String,
    imap_port: u16,
    imap_security: String,
    allowed_senders: String,
    token: String,
    reminder_enabled: bool,
    reminder_time: String,
    reminder_account: String,
    reminder_pool: String,
    reminder_tag: String,
    reminder_catchup: bool,
}

fn read_config(conn: &Connection) -> Res<StoredConfig> {
    let address = setting(conn, "mail_address", "")?;
    let login = setting(conn, "mail_login", "")?;
    let smtp_host = setting(conn, "mail_smtp_host", "")?;
    let smtp_port = parse_port(&setting(conn, "mail_smtp_port", "465")?, 465);
    let smtp_security = setting(conn, "mail_smtp_security", "ssl")?;
    let imap_host = setting(conn, "mail_imap_host", "")?;
    let imap_port = parse_port(&setting(conn, "mail_imap_port", "993")?, 993);
    let imap_security = setting(conn, "mail_imap_security", "ssl")?;
    let allowed_senders = setting(conn, "mail_allowed_senders", "")?;
    let token = setting(conn, "mail_token", "")?;
    let reminder_enabled = setting_bool(conn, "mail_reminder_enabled", false)?;
    let reminder_time = setting(conn, "mail_reminder_time", DEFAULT_REMINDER_TIME)?;
    let reminder_account = setting(conn, "mail_reminder_account", "")?;
    let reminder_pool = setting(conn, "mail_reminder_pool", "recurring")?;
    let reminder_tag = setting(conn, "mail_reminder_tag", DEFAULT_REMINDER_TAG)?;
    let reminder_catchup = setting_bool(conn, "mail_reminder_catchup", true)?;
    Ok(StoredConfig {
        address,
        login,
        smtp_host,
        smtp_port,
        smtp_security,
        imap_host,
        imap_port,
        imap_security,
        allowed_senders,
        token,
        reminder_enabled,
        reminder_time,
        reminder_account,
        reminder_pool,
        reminder_tag,
        reminder_catchup,
    })
}

fn password_set(data_dir: &Path) -> bool {
    secret::exists(data_dir)
}

fn is_configured(cfg: &StoredConfig, data_dir: &Path) -> bool {
    !cfg.address.is_empty()
        && password_set(data_dir)
        && !cfg.smtp_host.is_empty()
        && !cfg.imap_host.is_empty()
        && cfg.smtp_port > 0
        && cfg.imap_port > 0
}

fn load_transport_config(conn: &Connection, data_dir: &Path) -> Res<TransportConfig> {
    let cfg = read_config(conn)?;
    let address = validate_email(&cfg.address).map_err(AppError::validation)?;
    let login = if cfg.login.trim().is_empty() {
        address.clone()
    } else {
        clean_one_line(&cfg.login)
    };
    if login.is_empty() {
        return Err(AppError::validation("邮箱登录用户名无效"));
    }
    let smtp_host = validate_host(&cfg.smtp_host).map_err(AppError::validation)?;
    let imap_host = validate_host(&cfg.imap_host).map_err(AppError::validation)?;
    let smtp_security = normalize_security(&cfg.smtp_security)
        .ok_or_else(|| AppError::validation("SMTP 安全方式无效"))?
        .to_string();
    let imap_security = normalize_security(&cfg.imap_security)
        .ok_or_else(|| AppError::validation("IMAP 安全方式无效"))?
        .to_string();
    if cfg.smtp_port == 0 || cfg.imap_port == 0 {
        return Err(AppError::validation("SMTP/IMAP 端口必须大于 0"));
    }
    let password = secret::load_password(data_dir)?
        .filter(|p| !p.is_empty())
        .ok_or_else(|| AppError::validation("请先在「邮件」页填写并保存邮箱密码/授权码"))?;
    Ok(TransportConfig {
        address,
        login,
        password,
        smtp_host,
        smtp_port: cfg.smtp_port,
        smtp_security,
        imap_host,
        imap_port: cfg.imap_port,
        imap_security,
    })
}

fn effective_senders(cfg: &StoredConfig) -> Vec<String> {
    let mut out = normalize_senders(&cfg.allowed_senders).unwrap_or_default();
    if out.is_empty() {
        if let Ok(a) = validate_email(&cfg.address) {
            out.push(a);
        }
    }
    out
}

fn rem_config_tag(conn: &Connection) -> Res<String> {
    let t = clean_one_line(&setting(conn, "mail_reminder_tag", DEFAULT_REMINDER_TAG)?);
    Ok(if t.is_empty() {
        DEFAULT_REMINDER_TAG.to_string()
    } else {
        t
    })
}

fn reminder_since(conn: &Connection) -> Res<Option<String>> {
    Ok(db::get_setting(conn, "mail_reminder_since")?.filter(|v| !v.trim().is_empty()))
}

pub fn status(conn: &Connection, data_dir: &Path) -> Res<MailStatusView> {
    let cfg = read_config(conn)?;
    let state = read_state(conn)?;
    let reminder_rows: Vec<MailReminderView> = {
        let mut stmt = conn.prepare(
            "SELECT remind_date,kind,status,attempts,last_attempt_at,sent_at,error
             FROM mail_reminder ORDER BY remind_date DESC LIMIT 14",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(MailReminderView {
                    date: r.get(0)?,
                    kind: r.get(1)?,
                    status: r.get(2)?,
                    attempts: r.get(3)?,
                    last_attempt_at: r.get(4)?,
                    sent_at: r.get(5)?,
                    error: r.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    let message_rows: Vec<MailMessageView> = {
        let mut stmt = conn.prepare(
            "SELECT id,subject,from_addr,sent_at,status,error,item_count,fetched_at
             FROM mail_message ORDER BY fetched_at DESC, id DESC LIMIT 20",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(MailMessageView {
                    id: r.get(0)?,
                    subject: r.get(1)?,
                    from_addr: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    sent_at: r.get(3)?,
                    status: r.get(4)?,
                    error: r.get(5)?,
                    item_count: r.get(6)?,
                    fetched_at: r.get(7)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    let pending_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM mail_item WHERE status='pending'",
        [],
        |r| r.get(0),
    )?;
    let background_installed = setting_bool(conn, "mail_background_installed", false)?;
    let password_set = password_set(data_dir);
    let login = if cfg.login.is_empty() {
        // Same fallback as load_transport_config.
        cfg.address.clone()
    } else {
        cfg.login.clone()
    };
    Ok(MailStatusView {
        configured: is_configured(&cfg, data_dir),
        password_set,
        address: cfg.address,
        login,
        smtp_host: cfg.smtp_host,
        smtp_port: cfg.smtp_port,
        smtp_security: normalize_security(&cfg.smtp_security)
            .unwrap_or("ssl")
            .to_string(),
        imap_host: cfg.imap_host,
        imap_port: cfg.imap_port,
        imap_security: normalize_security(&cfg.imap_security)
            .unwrap_or("ssl")
            .to_string(),
        allowed_senders: cfg.allowed_senders,
        token: cfg.token,
        reminder_enabled: cfg.reminder_enabled,
        reminder_time: cfg.reminder_time,
        reminder_account: cfg.reminder_account,
        reminder_pool: if cfg.reminder_pool == "oneoff" {
            "oneoff"
        } else {
            "recurring"
        }
        .to_string(),
        reminder_tag: if cfg.reminder_tag.is_empty() {
            DEFAULT_REMINDER_TAG.to_string()
        } else {
            cfg.reminder_tag
        },
        reminder_catchup: cfg.reminder_catchup,
        background_installed,
        reminder_since: reminder_since(conn)?,
        last_worker_at: state.last_worker_at,
        last_worker_error: state.last_worker_error,
        last_sync_at: state.last_sync_at,
        last_sync_error: state.last_sync_error,
        pending_count,
        reminders: reminder_rows,
        messages: message_rows,
    })
}

pub fn save_settings(
    conn: &Connection,
    data_dir: &Path,
    input: MailSettingsInput,
) -> Res<MailStatusView> {
    let address = validate_email(&input.address).map_err(AppError::validation)?;
    let login_raw = clean_one_line(&input.login);
    let login = if login_raw.is_empty() {
        address.clone()
    } else {
        login_raw
    };
    let smtp_host = validate_host(&input.smtp_host).map_err(AppError::validation)?;
    let imap_host = validate_host(&input.imap_host).map_err(AppError::validation)?;
    if input.smtp_port == 0 || input.imap_port == 0 {
        return Err(AppError::validation("SMTP/IMAP 端口必须大于 0"));
    }
    let smtp_security = normalize_security(&input.smtp_security)
        .ok_or_else(|| AppError::validation("SMTP 安全方式应为 ssl / starttls / none"))?;
    let imap_security = normalize_security(&input.imap_security)
        .ok_or_else(|| AppError::validation("IMAP 安全方式应为 ssl / starttls / none"))?;
    let senders = normalize_senders(&input.allowed_senders).map_err(AppError::validation)?;
    let token = validate_token(&input.token).map_err(AppError::validation)?;
    let (hh, mm) = parse_hhmm(&input.reminder_time)
        .ok_or_else(|| AppError::validation("提醒时间格式应为 HH:MM"))?;
    let reminder_time = format!("{hh:02}:{mm:02}");
    let reminder_pool = match input.reminder_pool.trim().to_ascii_lowercase().as_str() {
        "recurring" => "recurring",
        "oneoff" | "one-off" => "oneoff",
        _ => return Err(AppError::validation("提醒默认预算池无效")),
    };
    let reminder_tag = {
        let t = clean_one_line(&input.reminder_tag);
        if t.is_empty() {
            DEFAULT_REMINDER_TAG.to_string()
        } else if t.chars().count() > 120 {
            return Err(AppError::validation("提醒默认 tag 过长（最多 120 个字符）"));
        } else {
            t
        }
    };
    let reminder_account = input.reminder_account.trim().to_string();
    if !reminder_account.is_empty() {
        let ok: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM account WHERE id=? AND archived=0",
                [&reminder_account],
                |r| r.get(0),
            )
            .optional()?;
        if ok.is_none() {
            return Err(AppError::validation("提醒默认账户不存在或已归档"));
        }
    } else if input.reminder_enabled {
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM account WHERE archived=0", [], |r| {
            r.get(0)
        })?;
        if n == 0 {
            return Err(AppError::validation("没有可用账户，请先创建一个账户"));
        }
    }

    let new_password = input.password.as_deref().filter(|p| !p.is_empty());
    if new_password.is_none() && !secret::exists(data_dir) {
        return Err(AppError::validation("请填写邮箱密码/授权码"));
    }
    if let Some(p) = new_password {
        secret::save_password(data_dir, p)?;
    }

    let old_cfg = read_config(conn)?;
    let old_enabled = old_cfg.reminder_enabled;
    // Changing mailbox identity/host invalidates the UID cursor: UIDVALIDITY is not a
    // globally unique mailbox id (many servers use 1), so keeping last_uid could silently
    // skip messages in the new mailbox. A fresh 7-day initial scan is safe; Message-ID
    // dedupe still prevents re-import of already-seen messages.
    let mailbox_changed = old_cfg.address != address
        || old_cfg.login != login
        || old_cfg.imap_host != imap_host
        || old_cfg.imap_port != input.imap_port
        || normalize_security(&old_cfg.imap_security) != Some(imap_security);
    let today = crate::domain::today();
    let set_since = input.reminder_enabled && (!old_enabled || reminder_since(conn)?.is_none());
    // Commit all settings + cursor reset atomically: a concurrent sync/worker/ticker can
    // never observe a half-updated mailbox config or a reset cursor with an old host.
    let tx = conn.unchecked_transaction()?;
    db::set_setting(&tx, "mail_address", &address)?;
    db::set_setting(&tx, "mail_login", &login)?;
    db::set_setting(&tx, "mail_smtp_host", &smtp_host)?;
    db::set_setting(&tx, "mail_smtp_port", &input.smtp_port.to_string())?;
    db::set_setting(&tx, "mail_smtp_security", smtp_security)?;
    db::set_setting(&tx, "mail_imap_host", &imap_host)?;
    db::set_setting(&tx, "mail_imap_port", &input.imap_port.to_string())?;
    db::set_setting(&tx, "mail_imap_security", imap_security)?;
    db::set_setting(&tx, "mail_allowed_senders", &senders.join(", "))?;
    db::set_setting(&tx, "mail_token", &token)?;
    db::set_setting(
        &tx,
        "mail_reminder_enabled",
        if input.reminder_enabled { "1" } else { "0" },
    )?;
    db::set_setting(&tx, "mail_reminder_time", &reminder_time)?;
    db::set_setting(&tx, "mail_reminder_account", &reminder_account)?;
    db::set_setting(&tx, "mail_reminder_pool", reminder_pool)?;
    db::set_setting(&tx, "mail_reminder_tag", &reminder_tag)?;
    db::set_setting(
        &tx,
        "mail_reminder_catchup",
        if input.reminder_catchup { "1" } else { "0" },
    )?;
    if set_since {
        // A newly enabled reminder does not retroactively remind yesterday.
        db::set_setting(&tx, "mail_reminder_since", &today)?;
    }
    if mailbox_changed {
        tx.execute(
            "UPDATE mail_state SET uidvalidity=NULL, last_uid=0, last_sync_at=NULL, last_sync_error=NULL WHERE id=1",
            [],
        )?;
    }
    tx.commit()?;
    status(conn, data_dir)
}

// ---------------------------------------------------------------------------
// State / pending rows
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
struct StateRow {
    uidvalidity: Option<u64>,
    last_uid: u64,
    last_sync_at: Option<String>,
    last_sync_error: Option<String>,
    last_worker_at: Option<String>,
    last_worker_error: Option<String>,
}

fn read_state(conn: &Connection) -> Res<StateRow> {
    let row = conn
        .query_row(
            "SELECT uidvalidity,last_uid,last_sync_at,last_sync_error,last_worker_at,last_worker_error
             FROM mail_state WHERE id=1",
            [],
            |r| {
                Ok(StateRow {
                    uidvalidity: r.get::<_, Option<i64>>(0)?.map(|v| v as u64),
                    last_uid: r.get::<_, i64>(1)?.max(0) as u64,
                    last_sync_at: r.get(2)?,
                    last_sync_error: r.get(3)?,
                    last_worker_at: r.get(4)?,
                    last_worker_error: r.get(5)?,
                })
            },
        )
        .optional()?;
    if let Some(row) = row {
        return Ok(row);
    }
    conn.execute("INSERT OR IGNORE INTO mail_state(id) VALUES (1)", [])?;
    Ok(StateRow::default())
}

fn update_sync_state(
    conn: &Connection,
    uidvalidity: u64,
    last_uid: u64,
    error: Option<&str>,
) -> Res<()> {
    let now = crate::domain::now_iso();
    conn.execute(
        "UPDATE mail_state SET uidvalidity=?, last_uid=?, last_sync_at=?, last_sync_error=? WHERE id=1",
        params![uidvalidity as i64, last_uid as i64, now, error],
    )?;
    Ok(())
}

fn record_sync_error(conn: &Connection, error: &str) -> Res<()> {
    let now = crate::domain::now_iso();
    conn.execute(
        "UPDATE mail_state SET last_sync_at=?, last_sync_error=? WHERE id=1",
        params![now, error],
    )?;
    Ok(())
}

pub fn pending_items(conn: &Connection) -> Res<Vec<MailItemView>> {
    let mut stmt = conn.prepare(
        "SELECT i.id,i.kind,i.tag,i.payload,m.sent_at,m.subject
         FROM mail_item i JOIN mail_message m ON m.id=i.message_id
         WHERE i.status='pending'
         ORDER BY COALESCE(m.sent_at,''), m.id, i.item_index",
    )?;
    let rows = stmt
        .query_map([], |r| {
            let payload: String = r.get(3)?;
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                payload,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, String>(5)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut out = Vec::with_capacity(rows.len());
    for (id, kind, tag, payload, sent_at, subject) in rows {
        let payload: Value = serde_json::from_str(&payload)?;
        out.push(MailItemView {
            id,
            kind,
            tag,
            payload,
            sent_at,
            subject,
        });
    }
    Ok(out)
}

pub fn ack_items(conn: &Connection, ids: &[String]) -> Res<u64> {
    if ids.is_empty() {
        return Ok(0);
    }
    if ids.len() > 1000 {
        return Err(AppError::validation("一次最多确认 1000 条记录"));
    }
    let now = crate::domain::now_iso();
    let mut n = 0u64;
    for id in ids {
        let changed = conn.execute(
            "UPDATE mail_item SET status='imported', imported_at=? WHERE id=? AND status='pending'",
            params![now, id],
        )?;
        n += changed as u64;
    }
    Ok(n)
}

// ---------------------------------------------------------------------------
// Reminder tick / test mail
// ---------------------------------------------------------------------------

/// Run one reminder tick inside the app or the headless worker. An SMTP configuration
/// problem is recorded on the reminder row as a failure (and retried later).
pub fn run_reminder_tick(conn: &Connection, data_dir: &Path) -> Res<TickOutcome> {
    reminder::tick(conn, Local::now(), |mail| {
        let cfg = load_transport_config(conn, data_dir).map_err(|e| e.message)?;
        send_mail(&cfg, &mail.to, &mail.raw)
    })
}

pub fn send_test_mail(conn: &Connection, data_dir: &Path) -> Res<String> {
    let mail = reminder::build_test_mail(conn)?;
    let cfg = load_transport_config(conn, data_dir)?;
    send_mail(&cfg, &mail.to, &mail.raw)
        .map_err(|e| AppError::internal(format!("发送测试邮件失败：{e}")))?;
    Ok(mail.message_id)
}

// ---------------------------------------------------------------------------
// IMAP sync → staging → DWIM
// ---------------------------------------------------------------------------

fn looks_missing(error: &str) -> bool {
    // Keep this narrow: only the transport's "message no longer exists" response should be
    // treated as a deleted UID. Broader words like "missing"/"not found" can appear in
    // unrelated protocol/network errors and must not silently skip mail.
    error.contains("不存在或已被删除") || error.to_ascii_lowercase().contains("no such message")
}

/// Network/TLS/timeout/auth failures are connection-level: abort without advancing past the
/// current UID so the same message is retried next time. Per-UID protocol errors (e.g. an
/// oversized literal) are recorded and skipped so one bad message cannot block all later mail.
fn is_fatal_fetch_error(error: &str) -> bool {
    ["网络错误", "超时", "TLS 错误", "认证失败"]
        .iter()
        .any(|prefix| error.starts_with(prefix))
}

fn strip_reply_prefixes(raw: &str) -> &str {
    let mut s = raw.trim();
    loop {
        let lower = s.to_ascii_lowercase();
        let mut cut = None;
        for p in ["re:", "re：", "回复:", "回复：", "答复:", "答复："] {
            if lower.starts_with(p) {
                cut = Some(p.len());
                break;
            }
        }
        match cut {
            Some(n) => s = s[n..].trim_start(),
            None => break,
        }
    }
    s
}

/// If the subject (after reply prefixes) starts with `[BF1]` / `[BF1:<token>]`, return
/// `Some(token)`. Used to report malformed BF1 subjects from allowlisted senders instead
/// of silently ignoring them, and to check the token before parsing.
fn bf1_prefix_info(raw: &str) -> Option<Option<String>> {
    let s = strip_reply_prefixes(raw);
    let lower = s.to_ascii_lowercase();
    if !lower.starts_with("[bf1") {
        return None;
    }
    let end = s.find(']')?;
    let inside = &s[1..end];
    // Match the `BF1` prefix case-insensitively, but preserve the token's original case:
    // tokens are configured/compared exactly (validate_token allows A-Z).
    if inside.eq_ignore_ascii_case("bf1") {
        Some(None)
    } else {
        // Use get() instead of byte slicing: `inside` may contain non-ASCII characters
        // before byte 4 (e.g. "[BF1中]"), and slicing at a non-char boundary would panic.
        let token = inside
            .get(..4)
            .filter(|p| p.eq_ignore_ascii_case("bf1:"))
            .and_then(|_| inside.get(4..))
            .map(|rest| rest.trim().to_string());
        token.map(Some)
    }
}

fn join_errors(errors: &[String]) -> String {
    let mut out = errors.join("\n");
    if out.chars().count() > MAX_ERRORS_CHARS {
        out = out.chars().take(MAX_ERRORS_CHARS).collect::<String>() + "\n…";
    }
    out
}

fn date_from_sent(sent_at: Option<&str>, today: &str) -> String {
    if let Some(s) = sent_at {
        let d = &s[..s.len().min(10)];
        if let Ok(nd) = NaiveDate::parse_from_str(d, "%Y-%m-%d") {
            if nd.format("%Y-%m-%d").to_string() == d {
                return d.to_string();
            }
        }
    }
    today.to_string()
}

fn message_exists(conn: &Connection, key: &str) -> Res<bool> {
    let n: i64 = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM mail_message WHERE message_key=?)",
        [key],
        |r| r.get(0),
    )?;
    Ok(n != 0)
}

struct MessageMeta<'a> {
    key: &'a str,
    uid: u64,
    uidvalidity: u64,
    subject: &'a str,
    from: &'a str,
    sent_at: Option<&'a str>,
}

fn store_message(
    conn: &Connection,
    meta: &MessageMeta<'_>,
    status: &str,
    error: Option<&str>,
    items: &[MappedItem],
) -> Res<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "INSERT INTO mail_message(message_key,uid,uidvalidity,subject,from_addr,sent_at,status,error,item_count,fetched_at)
         VALUES (?,?,?,?,?,?,?,?,?,?)",
        params![
            meta.key,
            meta.uid as i64,
            meta.uidvalidity as i64,
            meta.subject,
            meta.from,
            meta.sent_at,
            status,
            error,
            items.len() as i64,
            crate::domain::now_iso(),
        ],
    )?;
    let mid = tx.last_insert_rowid();
    let now = crate::domain::now_iso();
    for (i, item) in items.iter().enumerate() {
        let id = format!("mail-{}", crate::engine::new_id());
        let payload = serde_json::to_string(&item.payload)?;
        tx.execute(
            "INSERT INTO mail_item(id,message_id,item_index,kind,tag,payload,status,created_at)
             VALUES (?,?,?,?,?,?,'pending',?)",
            params![id, mid, i as i64, item.kind, item.tag, payload, now,],
        )?;
    }
    tx.commit()?;
    Ok(())
}

fn sync_error_result(conn: &Connection, error: String) -> Res<MailSyncResult> {
    record_sync_error(conn, &error)?;
    let items = pending_items(conn)?;
    Ok(MailSyncResult {
        scanned: 0,
        matched: 0,
        messages: Vec::new(),
        items,
        error: Some(error),
    })
}

fn sync_abort_with_progress(
    conn: &Connection,
    initial: bool,
    uidvalidity: u64,
    base_last: u64,
    processed_max: u64,
    error: String,
    scanned: i64,
    matched: i64,
    messages: Vec<MailSyncMessageView>,
) -> Res<MailSyncResult> {
    if !initial || processed_max > 0 {
        // Persist cursor progress before the failure so already handled messages are not
        // fetched again. For an initial sync with no progress, keep the old state so the
        // next attempt still uses the recent 7-day window instead of scanning from UID 1.
        update_sync_state(
            conn,
            uidvalidity,
            base_last.max(processed_max),
            Some(&error),
        )?;
    } else {
        record_sync_error(conn, &error)?;
    }
    let items = pending_items(conn)?;
    Ok(MailSyncResult {
        scanned,
        matched,
        messages,
        items,
        error: Some(error),
    })
}

/// Fetch new `[BF1]` mail from INBOX, stage valid records in `mail_item`, and return all
/// pending records. Never writes to the ledger. Network errors are returned inside
/// `MailSyncResult.error` (pending items from a previous run are still returned);
/// configuration errors are `Err`.
pub fn sync_mail(conn: &Connection, data_dir: &Path) -> Res<MailSyncResult> {
    let cfg = load_transport_config(conn, data_dir)?;
    let stored = read_config(conn)?;
    let state = read_state(conn)?;
    let mut sess = match ImapSession::connect(&cfg) {
        Ok(s) => s,
        Err(e) => return sync_error_result(conn, format!("连接邮箱失败：{e}")),
    };
    let (uidvalidity, uidnext) = match sess.mailbox_status() {
        Ok(v) => v,
        Err(e) => {
            sess.logout();
            return sync_error_result(conn, format!("读取邮箱状态失败：{e}"));
        }
    };
    let initial = state.uidvalidity != Some(uidvalidity);
    let base_last = if initial { 0 } else { state.last_uid };
    let mut candidates: Vec<u64> = if initial {
        let since = (Local::now().date_naive() - Duration::days(INITIAL_SYNC_DAYS))
            .format("%d-%b-%Y")
            .to_string();
        match sess.search_since(&since) {
            Ok(v) => v,
            Err(e) => {
                sess.logout();
                return sync_error_result(conn, format!("搜索邮件失败：{e}"));
            }
        }
    } else if uidnext == 0 || uidnext.saturating_sub(1) > state.last_uid {
        let first = state.last_uid.saturating_add(1).max(1);
        match sess.search_uids_from(first) {
            Ok(v) => v.into_iter().filter(|u| *u > state.last_uid).collect(),
            Err(e) => {
                sess.logout();
                return sync_error_result(conn, format!("搜索新邮件失败：{e}"));
            }
        }
    } else {
        Vec::new()
    };
    candidates.sort_unstable();
    candidates.dedup();
    let truncated = candidates.len() > MAX_CANDIDATES_PER_SYNC;
    if truncated {
        candidates.truncate(MAX_CANDIDATES_PER_SYNC);
    }

    let allowed_senders = effective_senders(&stored);
    let expected_token = stored.token.trim().to_string();
    let default_tag = rem_config_tag(conn)?;
    let today = Local::now().date_naive().format("%Y-%m-%d").to_string();
    let mut scanned = 0i64;
    let mut matched = 0i64;
    let mut messages: Vec<MailSyncMessageView> = Vec::new();
    let mut processed_max = 0u64;

    for uid in candidates {
        scanned += 1;
        let header_bytes = match sess.fetch_headers(uid) {
            Ok(b) => b,
            Err(e) if looks_missing(&e) => {
                processed_max = processed_max.max(uid);
                continue;
            }
            Err(e) if is_fatal_fetch_error(&e) => {
                let msg = format!("读取邮件头失败（UID {uid}）：{e}");
                sess.logout();
                return sync_abort_with_progress(
                    conn,
                    initial,
                    uidvalidity,
                    base_last,
                    processed_max,
                    msg,
                    scanned,
                    matched,
                    messages,
                );
            }
            Err(e) => {
                // Per-UID protocol error (e.g. an oversized header literal): record it and
                // move the cursor past this UID so one bad message cannot block the mailbox.
                let msg = format!("读取邮件头失败（UID {uid}）：{e}");
                let key = format!("uid:{uidvalidity}:{uid}");
                let placeholder = "（无法读取邮件头）";
                if !message_exists(conn, &key)? {
                    store_message(
                        conn,
                        &MessageMeta {
                            key: &key,
                            uid,
                            uidvalidity,
                            subject: placeholder,
                            from: "",
                            sent_at: None,
                        },
                        "error",
                        Some(&msg),
                        &[],
                    )?;
                }
                processed_max = processed_max.max(uid);
                messages.push(MailSyncMessageView {
                    subject: placeholder.into(),
                    sent_at: None,
                    status: "error".into(),
                    item_count: 0,
                    error: Some(msg.clone()),
                });
                sess.logout();
                return sync_abort_with_progress(
                    conn,
                    initial,
                    uidvalidity,
                    base_last,
                    processed_max,
                    msg,
                    scanned,
                    matched,
                    messages,
                );
            }
        };
        let headers = match mime::parse_headers(&header_bytes) {
            Ok(h) => h,
            Err(_) => {
                processed_max = processed_max.max(uid);
                continue;
            }
        };

        // Our own reminders/test mail, auto-replies, and unrelated senders are skipped
        // without parsing or storing them.
        if headers.auto_submitted || headers.headers.contains_key("x-boxfuture") {
            processed_max = processed_max.max(uid);
            continue;
        }
        if !allowed_senders
            .iter()
            .any(|s| s.eq_ignore_ascii_case(&headers.from_addr))
        {
            processed_max = processed_max.max(uid);
            continue;
        }
        // Prefix + token are checked before parsing so a wrong token stays invisible.
        let prefix = match bf1_prefix_info(&headers.subject) {
            Some(p) => p,
            None => {
                processed_max = processed_max.max(uid);
                continue;
            }
        };
        if !expected_token.is_empty() && prefix.as_deref() != Some(expected_token.as_str()) {
            processed_max = processed_max.max(uid);
            continue;
        }
        let key = match headers.message_id.as_deref().filter(|s| !s.is_empty()) {
            Some(id) => format!("mid:{id}"),
            None => format!("uid:{uidvalidity}:{uid}"),
        };
        if message_exists(conn, &key)? {
            processed_max = processed_max.max(uid);
            continue;
        }
        matched += 1;

        let subject_info: SubjectInfo = match parse_subject(&headers.subject) {
            Ok(s) => s,
            Err(e) => {
                // A malformed [BF1] subject from an allowlisted sender is reported so a
                // typo (unknown field, bad kind, …) does not vanish silently.
                let err = format!("主题无效：{e}");
                let sent = headers.sent_at.as_deref();
                store_message(
                    conn,
                    &MessageMeta {
                        key: &key,
                        uid,
                        uidvalidity,
                        subject: &headers.subject,
                        from: &headers.from_addr,
                        sent_at: sent,
                    },
                    "error",
                    Some(&err),
                    &[],
                )?;
                messages.push(MailSyncMessageView {
                    subject: headers.subject.clone(),
                    sent_at: headers.sent_at.clone(),
                    status: "error".into(),
                    item_count: 0,
                    error: Some(err),
                });
                processed_max = processed_max.max(uid);
                continue;
            }
        };
        let raw = match sess.fetch_message(uid) {
            Ok(b) => b,
            Err(e) if looks_missing(&e) => {
                // A message deleted between SEARCH and FETCH: skip it and move on.
                processed_max = processed_max.max(uid);
                continue;
            }
            Err(e) if is_fatal_fetch_error(&e) => {
                let msg = format!("读取邮件失败（UID {uid}）：{e}");
                sess.logout();
                return sync_abort_with_progress(
                    conn,
                    initial,
                    uidvalidity,
                    base_last,
                    processed_max,
                    msg,
                    scanned,
                    matched,
                    messages,
                );
            }
            Err(e) => {
                // Per-UID protocol error (e.g. raw message over the literal limit): record a
                // failed message and move past it instead of blocking the rest of INBOX.
                let msg = format!("读取邮件失败（UID {uid}）：{e}");
                let sent = headers.sent_at.as_deref();
                store_message(
                    conn,
                    &MessageMeta {
                        key: &key,
                        uid,
                        uidvalidity,
                        subject: &headers.subject,
                        from: &headers.from_addr,
                        sent_at: sent,
                    },
                    "error",
                    Some(&msg),
                    &[],
                )?;
                messages.push(MailSyncMessageView {
                    subject: headers.subject.clone(),
                    sent_at: headers.sent_at.clone(),
                    status: "error".into(),
                    item_count: 0,
                    error: Some(msg.clone()),
                });
                processed_max = processed_max.max(uid);
                sess.logout();
                return sync_abort_with_progress(
                    conn,
                    initial,
                    uidvalidity,
                    base_last,
                    processed_max,
                    msg,
                    scanned,
                    matched,
                    messages,
                );
            }
        };

        let full: ParsedMail = match mime::parse_message(&raw) {
            Ok(m) => m,
            Err(e) => {
                let err = format!("邮件解析失败：{e}");
                let sent = headers.sent_at.as_deref();
                store_message(
                    conn,
                    &MessageMeta {
                        key: &key,
                        uid,
                        uidvalidity,
                        subject: &headers.subject,
                        from: &headers.from_addr,
                        sent_at: sent,
                    },
                    "error",
                    Some(&err),
                    &[],
                )?;
                messages.push(MailSyncMessageView {
                    subject: headers.subject.clone(),
                    sent_at: headers.sent_at.clone(),
                    status: "error".into(),
                    item_count: 0,
                    error: Some(err),
                });
                processed_max = processed_max.max(uid);
                continue;
            }
        };
        // Defensive re-check from the full parse. Real IMAP servers only return the headers
        // requested in fetch_headers, but a non-compliant server could still reveal a
        // Precedence/X-Autoreply/X-BoxFuture header only now.
        if full.headers.auto_submitted || full.headers.headers.contains_key("x-boxfuture") {
            matched = matched.saturating_sub(1);
            processed_max = processed_max.max(uid);
            continue;
        }
        let sent_at = full
            .headers
            .sent_at
            .clone()
            .or_else(|| headers.sent_at.clone());
        let sent_date = date_from_sent(sent_at.as_deref(), &today);
        let mut parsed = parse_payload(
            &subject_info,
            &sent_date,
            full.body_text.as_deref(),
            &full.attachments,
        );
        // Emails without an explicit tag use the configured default tag (the same default
        // that reminder subjects carry). An explicit subject/row tag always wins.
        for rec in &mut parsed.records {
            let empty = rec
                .tag
                .as_deref()
                .map(|t| t.trim().is_empty())
                .unwrap_or(true);
            if empty {
                rec.tag = Some(default_tag.clone());
            }
        }
        let mapped = map::map_records(conn, &parsed.records);
        let mut errors = parsed.errors;
        errors.extend(mapped.errors);
        if parsed.records.is_empty() && errors.is_empty() {
            errors.push("没有识别到任何记录".into());
        }
        let status = if mapped.items.is_empty() {
            "error"
        } else if errors.is_empty() {
            "ok"
        } else {
            "partial"
        };
        let err_text = if errors.is_empty() {
            None
        } else {
            Some(join_errors(&errors))
        };
        let subject = if full.headers.subject.is_empty() {
            headers.subject.clone()
        } else {
            full.headers.subject.clone()
        };
        let from = if full.headers.from_addr.is_empty() {
            headers.from_addr.clone()
        } else {
            full.headers.from_addr.clone()
        };
        store_message(
            conn,
            &MessageMeta {
                key: &key,
                uid,
                uidvalidity,
                subject: &subject,
                from: &from,
                sent_at: sent_at.as_deref(),
            },
            status,
            err_text.as_deref(),
            &mapped.items,
        )?;
        messages.push(MailSyncMessageView {
            subject,
            sent_at,
            status: status.to_string(),
            item_count: mapped.items.len() as i64,
            error: err_text,
        });
        processed_max = processed_max.max(uid);
    }

    sess.logout();
    let new_last = if truncated {
        base_last.max(processed_max)
    } else {
        base_last.max(uidnext.saturating_sub(1)).max(processed_max)
    };
    update_sync_state(conn, uidvalidity, new_last, None)?;
    let items = pending_items(conn)?;
    Ok(MailSyncResult {
        scanned,
        matched,
        messages,
        items,
        error: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "boxfuture-mail-test-{tag}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_input(address: &str, imap_host: &str, password: Option<&str>) -> MailSettingsInput {
        MailSettingsInput {
            address: address.into(),
            login: address.into(),
            password: password.map(|p| p.to_string()),
            smtp_host: "127.0.0.1".into(),
            smtp_port: 2525,
            smtp_security: "none".into(),
            imap_host: imap_host.into(),
            imap_port: 1143,
            imap_security: "none".into(),
            allowed_senders: String::new(),
            token: String::new(),
            reminder_enabled: false,
            reminder_time: "21:00".into(),
            reminder_account: String::new(),
            reminder_pool: "recurring".into(),
            reminder_tag: "未分类".into(),
            reminder_catchup: true,
        }
    }

    #[test]
    fn bf1_prefix_preserves_token_case() {
        let s = "[BF1:MyToken] spot | date=2026-12-22";
        assert_eq!(
            bf1_prefix_info(s),
            Some(Some("MyToken".to_string())),
            "token case must be preserved; matching against the configured token is exact"
        );
        assert_eq!(
            bf1_prefix_info("Re: [BF1:MyToken] spot | date=2026-12-22"),
            Some(Some("MyToken".to_string()))
        );
        assert_eq!(
            bf1_prefix_info("[bf1:tok_1] spot"),
            Some(Some("tok_1".into()))
        );
        assert_eq!(bf1_prefix_info("[BF1] spot"), Some(None));
        assert_eq!(bf1_prefix_info("回复: [BF1] spot"), Some(None));
        assert_eq!(bf1_prefix_info("[BF1:] spot"), Some(Some(String::new())));
        assert_eq!(bf1_prefix_info("[BF10] spot"), None);
        assert_eq!(bf1_prefix_info("[BF1中] spot"), None);
        assert_eq!(bf1_prefix_info("[BF1é] spot"), None);
        assert_eq!(bf1_prefix_info("[bf1午餐] spot"), None);
        assert_eq!(
            bf1_prefix_info("[BF1:MyToken] spot"),
            Some(Some("MyToken".to_string()))
        );
        assert_eq!(bf1_prefix_info("hello [BF1] spot"), None);
        assert_eq!(bf1_prefix_info("Fwd: [BF1] spot"), None);
    }

    #[test]
    fn missing_detection_stays_narrow() {
        assert!(looks_missing(
            "协议错误：IMAP 获取邮件失败（UID 1）：服务器响应中没有 literal（邮件可能不存在或已被删除）"
        ));
        assert!(!looks_missing("网络错误：连接被重置"));
        assert!(!looks_missing("协议错误：not found"));
        assert!(!looks_missing("missing literal"));
        assert!(is_fatal_fetch_error("网络错误：连接被重置"));
        assert!(is_fatal_fetch_error("超时：读取邮件"));
        assert!(is_fatal_fetch_error("TLS 错误：握手失败"));
        assert!(!is_fatal_fetch_error(
            "协议错误：IMAP 获取邮件失败（UID 1）：literal 过大"
        ));
    }

    #[test]
    fn changing_mailbox_resets_sync_cursor() {
        let conn = db::open_memory().unwrap();
        db::setup_defaults(&conn).unwrap();
        let dir = temp_dir("cursor");
        save_settings(
            &conn,
            &dir,
            sample_input("me@example.com", "imap.one.test", Some("pw")),
        )
        .unwrap();
        conn.execute(
            "UPDATE mail_state SET uidvalidity=7, last_uid=42, last_sync_at='2026-12-22T00:00:00' WHERE id=1",
            [],
        )
        .unwrap();
        // Same mailbox / settings: cursor is preserved.
        save_settings(
            &conn,
            &dir,
            sample_input("me@example.com", "imap.one.test", None),
        )
        .unwrap();
        let (uv, last): (Option<i64>, i64) = conn
            .query_row(
                "SELECT uidvalidity,last_uid FROM mail_state WHERE id=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((uv, last), (Some(7), 42));
        // Different IMAP host: cursor must reset, otherwise UIDVALIDITY=1 on the new server
        // could silently skip messages.
        save_settings(
            &conn,
            &dir,
            sample_input("me@example.com", "imap.two.test", None),
        )
        .unwrap();
        let (uv, last): (Option<i64>, i64) = conn
            .query_row(
                "SELECT uidvalidity,last_uid FROM mail_state WHERE id=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((uv, last), (None, 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn abort_persists_processed_cursor_and_error() {
        let conn = db::open_memory().unwrap();
        conn.execute(
            "UPDATE mail_state SET uidvalidity=5, last_uid=10 WHERE id=1",
            [],
        )
        .unwrap();
        let res =
            sync_abort_with_progress(&conn, false, 5, 10, 42, "连接中断".into(), 3, 2, Vec::new())
                .unwrap();
        assert_eq!(res.error.as_deref(), Some("连接中断"));
        let (uv, last, err): (Option<i64>, i64, Option<String>) = conn
            .query_row(
                "SELECT uidvalidity,last_uid,last_sync_error FROM mail_state WHERE id=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((uv, last), (Some(5), 42));
        assert_eq!(err.as_deref(), Some("连接中断"));
    }

    #[test]
    fn abort_before_any_progress_keeps_initial_scan_state() {
        let conn = db::open_memory().unwrap();
        // Simulate a previous mailbox's cursor: UIDVALIDITY changed and nothing was handled.
        conn.execute(
            "UPDATE mail_state SET uidvalidity=2, last_uid=99 WHERE id=1",
            [],
        )
        .unwrap();
        sync_abort_with_progress(&conn, true, 3, 0, 0, "连接中断".into(), 0, 0, Vec::new())
            .unwrap();
        let (uv, last): (Option<i64>, i64) = conn
            .query_row(
                "SELECT uidvalidity,last_uid FROM mail_state WHERE id=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        // Keep the old state so the next attempt still uses the recent 7-day window.
        assert_eq!((uv, last), (Some(2), 99));
    }
}

//! Daily "no record" reminder: eligibility, atomic per-date claims, and mail composing.
//!
//! A reminder is composed as a reply-able `[BF1] spot | ...` message: the subject carries
//! the reminded date and the configured default account/pool/tag, so replying with
//! `35 午饭` lines (or CSV/JSON attachments) produces pending DWIM records for that date.

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use chrono::{DateTime, Duration, Local, NaiveDate, Timelike};
use rusqlite::{params, Connection, OptionalExtension};

use crate::db;
use crate::domain::{AppError, Res};

pub const RETRY_AFTER_MINUTES: i64 = 5;
pub const STALE_SENDING_MINUTES: i64 = 10;
const DEFAULT_TIME: &str = "21:00";
const DEFAULT_TAG: &str = "未分类";

#[derive(Debug, Clone)]
pub struct OutgoingMail {
    pub to: String,
    pub subject: String,
    pub body: String,
    pub raw: Vec<u8>,
    pub message_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TickOutcome {
    Disabled,
    NoTarget,
    Sent {
        date: String,
        kind: String,
        message_id: String,
    },
    Failed {
        date: String,
        kind: String,
        error: String,
    },
}

struct ReminderContext {
    to: String,
    token: String,
    account_name: String,
    pool: String,
    tag: String,
}

fn setting(conn: &Connection, key: &str, default: &str) -> Res<String> {
    Ok(db::get_setting(conn, key)?
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_string()))
}

fn one_line(s: &str) -> String {
    s.chars()
        .map(|c| if c == '\r' || c == '\n' { ' ' } else { c })
        .collect()
}

fn quote_subject_value(s: &str) -> String {
    let s = one_line(s);
    let needs = s.contains('|')
        || s.contains('"')
        || s.contains('\'')
        || s.contains('\\')
        || s.trim() != s
        || s.is_empty();
    if needs {
        let escaped = s.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\"{escaped}\"")
    } else {
        s
    }
}

fn encode_subject(s: &str) -> String {
    if s.is_ascii() {
        return one_line(s);
    }
    let mut words = Vec::new();
    let mut buf = String::new();
    for ch in s.chars() {
        if !buf.is_empty() && buf.len() + ch.len_utf8() > 30 {
            words.push(format!("=?UTF-8?B?{}?=", STANDARD.encode(buf.as_bytes())));
            buf.clear();
        }
        buf.push(ch);
    }
    if !buf.is_empty() {
        words.push(format!("=?UTF-8?B?{}?=", STANDARD.encode(buf.as_bytes())));
    }
    words.join(" ")
}

fn wrap_base64(s: &str) -> String {
    let encoded = STANDARD.encode(s.as_bytes());
    let mut out = String::new();
    for chunk in encoded.as_bytes().chunks(76) {
        if let Ok(part) = std::str::from_utf8(chunk) {
            out.push_str(part);
            out.push_str("\r\n");
        }
    }
    out
}

fn header_checked(value: &str, label: &str) -> Res<String> {
    if value.is_empty() || value.contains(['\r', '\n']) {
        return Err(AppError::validation(format!("{label}无效")));
    }
    Ok(value.trim().to_string())
}

fn load_context(conn: &Connection) -> Res<ReminderContext> {
    let address = setting(conn, "mail_address", "")?;
    if address.is_empty() {
        return Err(AppError::validation("请先在「邮件」页填写邮箱地址"));
    }
    let to = header_checked(&address, "收件邮箱地址")?;
    let token = setting(conn, "mail_token", "")?;

    let wanted = db::get_setting(conn, "mail_reminder_account")?
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    let account_name: String = if let Some(id) = wanted {
        conn.query_row(
            "SELECT name FROM account WHERE id=? AND archived=0",
            [&id],
            |r| r.get(0),
        )
        .optional()?
        .ok_or_else(|| AppError::validation("提醒默认账户不存在或已归档，请到「邮件」页重新选择"))?
    } else {
        conn.query_row(
            "SELECT name FROM account WHERE archived=0 ORDER BY sort,id LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()?
        .ok_or_else(|| AppError::validation("没有可用账户，请先创建一个账户"))?
    };

    let pool_raw = setting(conn, "mail_reminder_pool", "recurring")?;
    let pool = match pool_raw.to_ascii_lowercase().as_str() {
        "recurring" => "recurring",
        "oneoff" | "one-off" => "oneoff",
        _ => return Err(AppError::validation("提醒默认预算池无效")),
    };
    let tag = setting(conn, "mail_reminder_tag", DEFAULT_TAG)?;
    let tag = if tag.trim().is_empty() {
        DEFAULT_TAG.into()
    } else {
        tag
    };
    Ok(ReminderContext {
        to,
        token,
        account_name: one_line(&account_name),
        pool: pool.to_string(),
        tag: one_line(&tag),
    })
}

fn build_subject(ctx: &ReminderContext, date: &str) -> String {
    let prefix = if ctx.token.is_empty() {
        "[BF1]".to_string()
    } else {
        format!("[BF1:{}]", ctx.token)
    };
    format!(
        "{} spot | date={} | account={} | pool={} | tag={}",
        prefix,
        date,
        quote_subject_value(&ctx.account_name),
        ctx.pool,
        quote_subject_value(&ctx.tag),
    )
}

fn reply_instructions() -> &'static str {
    "直接回复本邮件，每行一笔（金额写在最前；备注用 | 分隔）：\n\
     35 午饭\n\
     18 咖啡 | 便利店\n\
     \n\
     主题里的 account / pool / tag 是这批记录的默认归属；要改就改主题。\n\
     也可以附 CSV / JSON 文件批量提交（格式见 boxfuture「邮件」页）。\n"
}

fn date_label(target: &str, today: &str) -> &'static str {
    if target == today {
        "（今天）"
    } else if let (Ok(t), Ok(n)) = (
        NaiveDate::parse_from_str(target, "%Y-%m-%d"),
        NaiveDate::parse_from_str(today, "%Y-%m-%d"),
    ) {
        if n - t == Duration::days(1) {
            "（昨天，补发）"
        } else {
            "（补发）"
        }
    } else {
        "（补发）"
    }
}

fn compose(
    ctx: &ReminderContext,
    subject: &str,
    body: &str,
    x_kind: &str,
    reminder_date: Option<&str>,
) -> OutgoingMail {
    let message_id = format!("<{}@boxfuture.local>", uuid::Uuid::new_v4().simple());
    let mut headers = String::new();
    headers.push_str(&format!("From: boxfuture <{}>\r\n", ctx.to));
    headers.push_str(&format!("To: <{}>\r\n", ctx.to));
    headers.push_str(&format!("Subject: {}\r\n", encode_subject(subject)));
    headers.push_str(&format!("Date: {}\r\n", Local::now().to_rfc2822()));
    headers.push_str(&format!("Message-ID: {message_id}\r\n"));
    headers.push_str("MIME-Version: 1.0\r\n");
    headers.push_str("Content-Type: text/plain; charset=utf-8\r\n");
    headers.push_str("Content-Transfer-Encoding: base64\r\n");
    headers.push_str(&format!("X-BoxFuture: {x_kind}\r\n"));
    if let Some(d) = reminder_date {
        headers.push_str(&format!("X-BoxFuture-Reminder-Date: {d}\r\n"));
    }
    headers.push_str("\r\n");
    let raw = format!("{headers}{}", wrap_base64(body)).into_bytes();
    OutgoingMail {
        to: ctx.to.clone(),
        subject: subject.to_string(),
        body: body.to_string(),
        raw,
        message_id,
    }
}

/// Reminder mail for a missed date. `today` is the local date at send time.
pub fn build_reminder_mail(
    conn: &Connection,
    target_date: &str,
    today: &str,
    catchup: bool,
) -> Res<OutgoingMail> {
    let ctx = load_context(conn)?;
    let subject = build_subject(&ctx, target_date);
    let body = format!(
        "---- 请把回复写在上方 ----\n\
         {target}{label}还没有记录。\n\n\
         {instructions}\n\
         这是 boxfuture 自动发送的{what}；提醒日期：{target}。\n",
        target = target_date,
        label = date_label(target_date, today),
        instructions = reply_instructions(),
        what = if catchup { "补发提醒" } else { "提醒" },
    );
    Ok(compose(
        &ctx,
        &subject,
        &body,
        "reminder",
        Some(target_date),
    ))
}

/// A test email that also works as a reply-able entry template for today.
pub fn build_test_mail(conn: &Connection) -> Res<OutgoingMail> {
    let ctx = load_context(conn)?;
    let today = crate::domain::today();
    let subject = build_subject(&ctx, &today);
    let body = format!(
        "---- 请把回复写在上方 ----\n\
         这是一封 boxfuture 测试邮件；也可以像提醒邮件一样直接回复它来记账。\n\n\
         {instructions}\n\
         测试邮件 · 记账日期：{today}。\n",
        instructions = reply_instructions(),
        today = today,
    );
    Ok(compose(&ctx, &subject, &body, "test", None))
}

/// A real ledger record for the day: manual entries and email-approved entries count;
/// auto-generated pass accruals (`meta.passId`) and month-close events do not.
pub fn has_real_record(conn: &Connection, date: &str) -> Res<bool> {
    let n: i64 = conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM ledger_event
             WHERE accrual_date=?1
               AND kind <> 'period_close'
               AND NOT (kind='accrual' AND meta IS NOT NULL AND meta LIKE '%\"passId\"%')
         )",
        [date],
        |r| r.get(0),
    )?;
    Ok(n != 0)
}

fn month_is_closed(conn: &Connection, date: &str) -> Res<bool> {
    let month = crate::domain::month_of(date);
    let status: Option<String> = conn
        .query_row("SELECT status FROM period WHERE month=?", [&month], |r| {
            r.get(0)
        })
        .optional()?;
    Ok(status.as_deref() == Some("closed"))
}

fn parse_date(v: &str) -> Option<NaiveDate> {
    let v = v.trim();
    NaiveDate::parse_from_str(v, "%Y-%m-%d")
        .ok()
        .filter(|d| d.format("%Y-%m-%d").to_string() == v)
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

fn parse_local(ts: &str) -> Option<chrono::NaiveDateTime> {
    chrono::NaiveDateTime::parse_from_str(ts.trim(), "%Y-%m-%dT%H:%M:%S").ok()
}

fn truncate_err(s: &str) -> String {
    s.chars().take(1200).collect()
}

/// Whether a reminder for `date` may be attempted now. A sent reminder never retries;
/// failed attempts retry after 5 minutes; an in-flight `sending` claim is considered
/// stale after 10 minutes (e.g. the process crashed mid-send).
fn attempt_allowed(conn: &Connection, date: &str, now: DateTime<Local>) -> Res<bool> {
    let row: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT status, last_attempt_at FROM mail_reminder WHERE remind_date=?",
            [date],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((status, last)) = row else {
        return Ok(true);
    };
    let last = last.as_deref().and_then(parse_local);
    let now_naive = now.naive_local();
    Ok(match status.as_str() {
        "sent" => false,
        "sending" => match last {
            Some(t) => now_naive - t >= Duration::minutes(STALE_SENDING_MINUTES),
            None => true,
        },
        "failed" => match last {
            Some(t) => now_naive - t >= Duration::minutes(RETRY_AFTER_MINUTES),
            None => true,
        },
        _ => true,
    })
}

fn reminder_attempted(conn: &Connection, date: &str) -> Res<bool> {
    let n: i64 = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM mail_reminder WHERE remind_date=?)",
        [date],
        |r| r.get(0),
    )?;
    Ok(n != 0)
}

/// Atomically claim the date. Returns the claim token when this call owns the send; a stale
/// `sending` claim may be taken over, and the old owner's later mark_* calls then become
/// no-ops because they no longer match the stored claim_token.
fn claim(conn: &Connection, date: &str, kind: &str, now: DateTime<Local>) -> Res<Option<String>> {
    let now_s = now.format("%Y-%m-%dT%H:%M:%S").to_string();
    let stale_s = (now - Duration::minutes(STALE_SENDING_MINUTES))
        .format("%Y-%m-%dT%H:%M:%S")
        .to_string();
    let token = uuid::Uuid::new_v4().simple().to_string();
    let n = conn.execute(
        "INSERT INTO mail_reminder(remind_date,kind,status,attempts,last_attempt_at,error,claim_token)
         VALUES (?1,?2,'sending',1,?3,NULL,?5)
         ON CONFLICT(remind_date) DO UPDATE SET
             kind=excluded.kind,
             status='sending',
             attempts=mail_reminder.attempts+1,
             last_attempt_at=excluded.last_attempt_at,
             error=NULL,
             claim_token=excluded.claim_token
         WHERE mail_reminder.status <> 'sent'
           AND NOT (mail_reminder.status='sending'
                    AND mail_reminder.last_attempt_at IS NOT NULL
                    AND mail_reminder.last_attempt_at > ?4)",
        params![date, kind, now_s, stale_s, token],
    )?;
    Ok(if n == 1 { Some(token) } else { None })
}

fn mark_sent(
    conn: &Connection,
    date: &str,
    message_id: &str,
    now: DateTime<Local>,
    claim_token: &str,
) -> Res<()> {
    conn.execute(
        "UPDATE mail_reminder SET status='sent', sent_at=?, message_id=?, error=NULL
         WHERE remind_date=? AND status='sending' AND claim_token=?",
        params![
            now.format("%Y-%m-%dT%H:%M:%S").to_string(),
            message_id,
            date,
            claim_token
        ],
    )?;
    Ok(())
}

fn mark_failed(conn: &Connection, date: &str, error: &str, claim_token: &str) -> Res<()> {
    conn.execute(
        "UPDATE mail_reminder SET status='failed', error=?
         WHERE remind_date=? AND status='sending' AND claim_token=?",
        params![truncate_err(error), date, claim_token],
    )?;
    Ok(())
}

/// Check once and, when due, claim + send a reminder. `sender` is injectable for tests.
pub fn tick<F>(conn: &Connection, now: DateTime<Local>, sender: F) -> Res<TickOutcome>
where
    F: FnOnce(&OutgoingMail) -> Result<(), String>,
{
    // Read enabled/time/catchup/since without relying on Local::now() for the target date,
    // so tests can pass a deterministic `now`.
    let enabled = db::get_setting(conn, "mail_reminder_enabled")?
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    if !enabled {
        return Ok(TickOutcome::Disabled);
    }
    let time = setting(conn, "mail_reminder_time", DEFAULT_TIME)?;
    let (hh, mm) = parse_hhmm(&time)
        .ok_or_else(|| AppError::validation(format!("提醒时间格式应为 HH:MM：{time}")))?;
    let catchup = db::get_setting(conn, "mail_reminder_catchup")?
        .map(|v| !(v == "0" || v.eq_ignore_ascii_case("false")))
        .unwrap_or(true);

    let today = now.date_naive();
    let today_s = today.format("%Y-%m-%d").to_string();
    let yesterday = today - Duration::days(1);
    let yesterday_s = yesterday.format("%Y-%m-%d").to_string();

    let since = match db::get_setting(conn, "mail_reminder_since")?.and_then(|v| parse_date(&v)) {
        Some(d) => d,
        None => {
            db::set_setting(conn, "mail_reminder_since", &today_s)?;
            today
        }
    };

    let now_minutes = now.hour() * 60 + now.minute();
    let due_today = now_minutes >= hh * 60 + mm;

    let today_candidate = due_today
        && today >= since
        && !has_real_record(conn, &today_s)?
        && !month_is_closed(conn, &today_s)?;
    if today_candidate {
        if attempt_allowed(conn, &today_s, now)? {
            return run_send(conn, &today_s, "today", &today_s, false, now, sender);
        }
        return Ok(TickOutcome::NoTarget);
    }

    // If today's reminder was already attempted (sent / sending / waiting to retry), never
    // send a catch-up for yesterday in the same day — even if today later gets a real entry
    // or is closed. This keeps "at most one reminder email per day" and avoids two mails in
    // quick succession.
    if catchup && !reminder_attempted(conn, &today_s)? {
        let yesterday_candidate = yesterday >= since
            && !has_real_record(conn, &yesterday_s)?
            && !month_is_closed(conn, &yesterday_s)?
            && attempt_allowed(conn, &yesterday_s, now)?;
        if yesterday_candidate {
            return run_send(conn, &yesterday_s, "catchup", &today_s, true, now, sender);
        }
    }
    Ok(TickOutcome::NoTarget)
}

fn run_send<F>(
    conn: &Connection,
    target_date: &str,
    kind: &str,
    today: &str,
    catchup: bool,
    now: DateTime<Local>,
    sender: F,
) -> Res<TickOutcome>
where
    F: FnOnce(&OutgoingMail) -> Result<(), String>,
{
    let claim_token = match claim(conn, target_date, kind, now)? {
        Some(t) => t,
        None => return Ok(TickOutcome::NoTarget),
    };
    let mail = match build_reminder_mail(conn, target_date, today, catchup) {
        Ok(m) => m,
        Err(e) => {
            mark_failed(conn, target_date, &e.message, &claim_token)?;
            return Ok(TickOutcome::Failed {
                date: target_date.to_string(),
                kind: kind.to_string(),
                error: e.message,
            });
        }
    };
    match sender(&mail) {
        Ok(()) => {
            mark_sent(conn, target_date, &mail.message_id, now, &claim_token)?;
            Ok(TickOutcome::Sent {
                date: target_date.to_string(),
                kind: kind.to_string(),
                message_id: mail.message_id,
            })
        }
        Err(e) => {
            mark_failed(conn, target_date, &e, &claim_token)?;
            Ok(TickOutcome::Failed {
                date: target_date.to_string(),
                kind: kind.to_string(),
                error: truncate_err(&e),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use chrono::TimeZone;

    fn setup() -> Connection {
        let conn = db::open_memory().unwrap();
        db::setup_defaults(&conn).unwrap();
        db::set_setting(&conn, "mail_address", "me@example.com").unwrap();
        db::set_setting(&conn, "mail_reminder_enabled", "1").unwrap();
        db::set_setting(&conn, "mail_reminder_time", "21:00").unwrap();
        db::set_setting(&conn, "mail_reminder_account", "acc_daily").unwrap();
        db::set_setting(&conn, "mail_reminder_since", "2026-12-20").unwrap();
        conn
    }

    fn at(y: i32, m: u32, d: u32, h: u32, min: u32) -> DateTime<Local> {
        Local.with_ymd_and_hms(y, m, d, h, min, 0).unwrap()
    }

    #[test]
    fn real_record_excludes_pass_accrual_and_close() {
        let conn = setup();
        assert!(!has_real_record(&conn, "2026-12-22").unwrap());
        // period close event is not a user record
        conn.execute(
            "INSERT INTO ledger_event(id,kind,direction,accrual_date,budget_month,status,created_at)
             VALUES ('e1','period_close','neutral','2026-12-22','2026-12','normal','x')",
            [],
        )
        .unwrap();
        assert!(!has_real_record(&conn, "2026-12-22").unwrap());
        // pass-generated accrual is not a user record
        conn.execute(
            "INSERT INTO ledger_event(id,kind,direction,accrual_date,budget_month,meta,status,created_at)
             VALUES ('e2','accrual','expense','2026-12-22','2026-12','{\"passId\":1,\"passDate\":\"2026-12-22\"}','estimated','x')",
            [],
        )
        .unwrap();
        assert!(!has_real_record(&conn, "2026-12-22").unwrap());
        // manual entry counts
        conn.execute(
            "INSERT INTO ledger_event(id,kind,direction,accrual_date,budget_month,status,created_at)
             VALUES ('e3','spot','expense','2026-12-22','2026-12','normal','x')",
            [],
        )
        .unwrap();
        assert!(has_real_record(&conn, "2026-12-22").unwrap());
    }

    #[test]
    fn sends_today_after_time_then_suppresses_duplicates() {
        let conn = setup();
        let now = at(2026, 12, 22, 21, 0);
        let sent = std::cell::RefCell::new(Vec::new());
        let out = tick(&conn, now, |m| {
            sent.borrow_mut().push(m.subject.clone());
            Ok(())
        })
        .unwrap();
        assert!(
            matches!(out, TickOutcome::Sent { ref date, ref kind, .. } if date == "2026-12-22" && kind == "today")
        );
        let out = tick(&conn, now, |_| Ok(())).unwrap();
        assert_eq!(out, TickOutcome::NoTarget);
        assert_eq!(sent.borrow().len(), 1);
        let subject = sent.borrow()[0].clone();
        assert!(
            subject.starts_with(
                "[BF1] spot | date=2026-12-22 | account=日常卡 | pool=recurring | tag=未分类"
            ),
            "{subject}"
        );
    }

    #[test]
    fn no_reminder_before_time_and_no_real_record_required() {
        let conn = setup();
        let now = at(2026, 12, 22, 20, 59);
        db::set_setting(&conn, "mail_reminder_catchup", "0").unwrap();
        let out = tick(&conn, now, |_| Ok(())).unwrap();
        assert_eq!(out, TickOutcome::NoTarget);
        // before 21:00, yesterday (no record) is eligible for catch-up
        db::set_setting(&conn, "mail_reminder_since", "2026-12-21").unwrap();
        db::set_setting(&conn, "mail_reminder_catchup", "1").unwrap();
        let out = tick(&conn, now, |_| Ok(())).unwrap();
        assert!(
            matches!(out, TickOutcome::Sent { ref date, ref kind, .. } if date == "2026-12-21" && kind == "catchup")
        );
    }

    #[test]
    fn catchup_can_be_disabled() {
        let conn = setup();
        db::set_setting(&conn, "mail_reminder_since", "2026-12-21").unwrap();
        db::set_setting(&conn, "mail_reminder_catchup", "0").unwrap();
        let out = tick(&conn, at(2026, 12, 22, 9, 0), |_| Ok(())).unwrap();
        assert_eq!(out, TickOutcome::NoTarget);
    }

    #[test]
    fn failed_reminder_retries_after_backoff_and_does_not_count_as_sent() {
        let conn = setup();
        let now = at(2026, 12, 22, 21, 0);
        let out = tick(&conn, now, |_| Err("smtp down".into())).unwrap();
        assert!(matches!(out, TickOutcome::Failed { ref error, .. } if error == "smtp down"));
        // immediately retrying is suppressed
        let out = tick(&conn, now + Duration::minutes(1), |_| Ok(())).unwrap();
        assert_eq!(out, TickOutcome::NoTarget);
        // after 5 minutes it retries and can succeed
        let out = tick(&conn, now + Duration::minutes(6), |_| Ok(())).unwrap();
        assert!(matches!(out, TickOutcome::Sent { .. }));
        let row: (String, i64) = conn
            .query_row(
                "SELECT status, attempts FROM mail_reminder WHERE remind_date='2026-12-22'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(row, ("sent".into(), 2));
    }

    #[test]
    fn stale_claim_takeover_prevents_old_owner_from_clobbering_status() {
        let conn = setup();
        let now = at(2026, 12, 22, 21, 0);
        let old = claim(&conn, "2026-12-22", "today", now).unwrap().unwrap();
        let new = claim(&conn, "2026-12-22", "today", now + Duration::minutes(11))
            .unwrap()
            .unwrap();
        assert_ne!(old, new);
        // The old owner wakes up late and tries to mark failure: must be a no-op.
        mark_failed(&conn, "2026-12-22", "late failure", &old).unwrap();
        let status: String = conn
            .query_row(
                "SELECT status FROM mail_reminder WHERE remind_date='2026-12-22'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status, "sending");
        // The new owner completes successfully.
        mark_sent(&conn, "2026-12-22", "<new@boxfuture.local>", now, &new).unwrap();
        let (status, err): (String, Option<String>) = conn
            .query_row(
                "SELECT status,error FROM mail_reminder WHERE remind_date='2026-12-22'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "sent");
        assert!(err.is_none());
    }

    #[test]
    fn manual_record_for_today_skips_today_reminder() {
        let conn = setup();
        db::set_setting(&conn, "mail_reminder_since", "2026-12-22").unwrap();
        conn.execute(
            "INSERT INTO ledger_event(id,kind,direction,accrual_date,budget_month,status,created_at)
             VALUES ('manual','spot','expense','2026-12-22','2026-12','normal','x')",
            [],
        )
        .unwrap();
        let out = tick(&conn, at(2026, 12, 22, 21, 0), |_| Ok(())).unwrap();
        assert_eq!(out, TickOutcome::NoTarget);
    }

    #[test]
    fn no_catchup_for_yesterday_after_today_was_already_attempted() {
        let conn = setup();
        // Today gets a real entry after today's reminder was sent; yesterday still has no
        // entry and is otherwise eligible for catch-up. We should not send a second mail.
        conn.execute(
            "INSERT INTO ledger_event(id,kind,direction,accrual_date,budget_month,status,created_at)
             VALUES ('manual','spot','expense','2026-12-22','2026-12','normal','x')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO mail_reminder(remind_date,kind,status,attempts,last_attempt_at,sent_at)
             VALUES ('2026-12-22','today','sent',1,'2026-12-22T21:00:00','2026-12-22T21:00:00')",
            [],
        )
        .unwrap();
        let out = tick(&conn, at(2026, 12, 22, 22, 0), |_| Ok(())).unwrap();
        assert_eq!(out, TickOutcome::NoTarget);
    }

    #[test]
    fn closed_month_skips_reminder() {
        let conn = setup();
        db::set_setting(&conn, "mail_reminder_since", "2026-12-22").unwrap();
        conn.execute(
            "INSERT INTO period(month,status) VALUES ('2026-12','closed')",
            [],
        )
        .unwrap();
        let out = tick(&conn, at(2026, 12, 22, 21, 0), |_| Ok(())).unwrap();
        assert_eq!(out, TickOutcome::NoTarget);
    }

    #[test]
    fn reminder_body_is_reply_ready_and_subject_quotes_special_values() {
        let conn = setup();
        db::set_setting(&conn, "mail_account_placeholder", "x").unwrap();
        db::set_setting(&conn, "mail_token", "tok_1").unwrap();
        db::set_setting(&conn, "mail_reminder_tag", "餐 | 饮").unwrap();
        let m = build_reminder_mail(&conn, "2026-12-22", "2026-12-22", false).unwrap();
        assert!(m.subject.starts_with("[BF1:tok_1] spot | date=2026-12-22 | account=日常卡 | pool=recurring | tag=\"餐 | 饮\""), "{}", m.subject);
        assert!(m.body.contains("35 午饭"));
        assert!(m.body.starts_with("---- 请把回复写在上方 ----"));
        let raw = String::from_utf8_lossy(&m.raw);
        assert!(raw.contains("X-BoxFuture: reminder"));
        assert!(raw.contains("X-BoxFuture-Reminder-Date: 2026-12-22"));
        assert!(raw.contains("Subject: =?UTF-8?B?"));
        assert!(raw.contains("Content-Transfer-Encoding: base64"));
    }
}

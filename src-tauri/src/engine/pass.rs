use super::{new_id, Book, EventDraft};
use crate::domain::*;
use chrono::{Datelike, Duration, NaiveDate};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PassInput {
    pub name: String,
    pub account_id: String,
    pub pool: Pool,
    pub amount: i64,
    pub schedule: String,
    pub schedule_arg: Option<String>,
    pub note: Option<String>,
}

#[derive(Debug, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct PassView {
    pub id: i64,
    pub name: String,
    pub account_id: String,
    pub account_name: Option<String>,
    pub pool: String,
    pub amount: i64,
    pub schedule: String,
    pub schedule_arg: String,
    pub start_date: String,
    pub active: bool,
    pub note: Option<String>,
    pub occurrences_this_month: i64,
    pub total_this_month: i64,
}

struct PassRow {
    name: String,
    account_id: String,
    pool: String,
    amount: i64,
    schedule: String,
    schedule_arg: String,
    start_date: String,
    active: bool,
    deleted: bool,
    note: Option<String>,
}

/// 规整并校验周期参数：
/// daily: 空；weekly: "1,3,5"（1=周一…7=周日）；interval: "3"；monthly: "1,15"（1～31）。
fn normalize_arg(schedule: &str, arg: &str) -> Res<String> {
    match schedule {
        "daily" => Ok(String::new()),
        "weekly" => {
            let mut days: Vec<u32> = Vec::new();
            for part in arg.split(',') {
                let part = part.trim();
                if part.is_empty() {
                    continue;
                }
                let d: u32 = part
                    .parse()
                    .map_err(|_| AppError::validation("每周几的格式无效"))?;
                if !(1..=7).contains(&d) {
                    return Err(AppError::validation("每周几应为 1～7（周一=1）"));
                }
                days.push(d);
            }
            if days.is_empty() {
                return Err(AppError::validation("请选择每周几"));
            }
            days.sort_unstable();
            days.dedup();
            Ok(days
                .iter()
                .map(|d| d.to_string())
                .collect::<Vec<_>>()
                .join(","))
        }
        "interval" => {
            let n: i64 = arg
                .trim()
                .parse()
                .map_err(|_| AppError::validation("每 N 天需要一个正整数"))?;
            if !(1..=366).contains(&n) {
                return Err(AppError::validation("每 N 天应在 1～366 之间"));
            }
            Ok(n.to_string())
        }
        "monthly" => {
            let mut days: Vec<u32> = Vec::new();
            for part in arg.split(',') {
                let part = part.trim();
                if part.is_empty() {
                    continue;
                }
                let d: u32 = part
                    .parse()
                    .map_err(|_| AppError::validation("每月几号的格式无效"))?;
                if !(1..=31).contains(&d) {
                    return Err(AppError::validation("每月几号应为 1～31"));
                }
                days.push(d);
            }
            if days.is_empty() {
                return Err(AppError::validation("请选择每月几号"));
            }
            days.sort_unstable();
            days.dedup();
            Ok(days
                .iter()
                .map(|d| d.to_string())
                .collect::<Vec<_>>()
                .join(","))
        }
        _ => Err(AppError::validation("不支持的周期类型")),
    }
}

/// 某通行证在指定月份的所有发生日（按日期升序、去重）。
/// 只生成 >= start_date 的发生日；短月时「每月 N 号」夹到月末；「每 N 天」以 start_date 为锚点连续计数。
pub fn pass_dates(schedule: &str, arg: &str, start_date: &str, month: &str) -> Vec<String> {
    let start = match NaiveDate::parse_from_str(start_date, "%Y-%m-%d") {
        Ok(d) => d,
        Err(_) => return Vec::new(),
    };
    let first = match NaiveDate::parse_from_str(&month_start(month), "%Y-%m-%d") {
        Ok(d) => d,
        Err(_) => return Vec::new(),
    };
    let last = match NaiveDate::parse_from_str(&month_end(month), "%Y-%m-%d") {
        Ok(d) => d,
        Err(_) => return Vec::new(),
    };
    let lo = if start > first { start } else { first };
    if lo > last {
        return Vec::new();
    }
    let fmt = |d: NaiveDate| d.format("%Y-%m-%d").to_string();
    let mut out: Vec<String> = Vec::new();

    match schedule {
        "daily" => {
            let mut d = lo;
            while d <= last {
                out.push(fmt(d));
                d += Duration::days(1);
            }
        }
        "weekly" => {
            let days: Vec<u32> = arg
                .split(',')
                .filter_map(|s| s.trim().parse::<u32>().ok())
                .collect();
            let mut d = lo;
            while d <= last {
                if days.contains(&d.weekday().number_from_monday()) {
                    out.push(fmt(d));
                }
                d += Duration::days(1);
            }
        }
        "interval" => {
            let n: i64 = match arg.trim().parse() {
                Ok(v) if v > 0 => v,
                _ => return Vec::new(),
            };
            let mut d = start;
            while d < lo {
                d += Duration::days(n);
            }
            while d <= last {
                out.push(fmt(d));
                d += Duration::days(n);
            }
        }
        "monthly" => {
            let days: Vec<u32> = arg
                .split(',')
                .filter_map(|s| s.trim().parse::<u32>().ok())
                .collect();
            let dim = last.day();
            for dd in days {
                let day = dd.min(dim).max(1);
                if let Some(d) = NaiveDate::from_ymd_opt(last.year(), last.month(), day) {
                    if d >= lo && d <= last {
                        out.push(fmt(d));
                    }
                }
            }
            out.sort();
            out.dedup();
        }
        _ => {}
    }

    out.retain(|d| d.as_str() >= start_date);
    out.sort();
    out.dedup();
    out
}

impl<'a> Book<'a> {
    fn pass_row(&self, id: i64) -> Res<Option<PassRow>> {
        let row = self
            .conn
            .query_row(
                "SELECT name,account_id,pool,amount,schedule,schedule_arg,start_date,active,deleted,note
                 FROM pass WHERE id=?",
                [id],
                |r| {
                    Ok(PassRow {
                        name: r.get(0)?,
                        account_id: r.get(1)?,
                        pool: r.get(2)?,
                        amount: r.get(3)?,
                        schedule: r.get(4)?,
                        schedule_arg: r.get(5)?,
                        start_date: r.get(6)?,
                        active: r.get::<_, i64>(7)? != 0,
                        deleted: r.get::<_, i64>(8)? != 0,
                        note: r.get(9)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    fn pass_view(&self, id: i64) -> Res<PassView> {
        let month = current_month();
        let (
            id,
            name,
            account_id,
            account_name,
            pool,
            amount,
            schedule,
            schedule_arg,
            start_date,
            active,
            note,
            cnt,
        ): (
            i64,
            String,
            String,
            Option<String>,
            String,
            i64,
            String,
            String,
            String,
            i64,
            Option<String>,
            i64,
        ) = self.conn.query_row(
            "SELECT p.id,p.name,p.account_id,a.name,p.pool,p.amount,p.schedule,p.schedule_arg,
                    p.start_date,p.active,p.note,
                    (SELECT COUNT(*) FROM pass_occurrence o
                     WHERE o.pass_id=p.id AND substr(o.occurrence_date,1,7)=?)
             FROM pass p LEFT JOIN account a ON a.id=p.account_id WHERE p.id=?",
            params![month, id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                    r.get(9)?,
                    r.get(10)?,
                    r.get(11)?,
                ))
            },
        )?;
        Ok(PassView {
            id,
            name,
            account_id,
            account_name,
            pool,
            amount,
            schedule,
            schedule_arg,
            start_date,
            active: active != 0,
            note,
            occurrences_this_month: cnt,
            total_this_month: cnt * amount,
        })
    }

    pub fn list_passes(&self) -> Res<Vec<PassView>> {
        let ids: Vec<i64> = {
            let mut stmt = self
                .conn
                .prepare("SELECT id FROM pass WHERE deleted=0 ORDER BY id")?;
            let rows = stmt
                .query_map([], |r| r.get::<_, i64>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };
        let mut out = Vec::new();
        for id in ids {
            out.push(self.pass_view(id)?);
        }
        Ok(out)
    }

    pub fn create_pass(&self, input: PassInput) -> Res<PassView> {
        let name = input.name.trim().to_string();
        if name.is_empty() {
            return Err(AppError::validation("请填写通行证名称"));
        }
        if input.amount <= 0 {
            return Err(AppError::validation("金额必须大于 0"));
        }
        let acc = self.account(&input.account_id)?;
        if acc.archived {
            return Err(AppError::validation("该账户已归档，不能创建通行证"));
        }
        let arg = normalize_arg(&input.schedule, input.schedule_arg.as_deref().unwrap_or(""))?;
        let start_date = today();
        let now = now_iso();
        self.conn.execute(
            "INSERT INTO pass(name,account_id,pool,amount,schedule,schedule_arg,start_date,
                              active,deleted,note,created_at,updated_at)
             VALUES (?,?,?,?,?,?,?,1,0,?,?,?)",
            params![
                name,
                acc.id,
                input.pool.as_str(),
                input.amount,
                input.schedule,
                arg,
                start_date,
                input.note,
                now,
                now
            ],
        )?;
        let id = self.conn.last_insert_rowid();
        self.generate_pass_month(id, &current_month(), Some(&start_date))?;
        self.pass_view(id)
    }

    pub fn set_pass_active(&self, id: i64, active: bool) -> Res<()> {
        let n = self.conn.execute(
            "UPDATE pass SET active=?, updated_at=? WHERE id=? AND deleted=0",
            params![if active { 1 } else { 0 }, now_iso(), id],
        )?;
        if n == 0 {
            return Err(AppError::not_found("通行证不存在"));
        }
        if active {
            let today = today();
            self.generate_pass_month(id, &current_month(), Some(&today))?;
        }
        Ok(())
    }

    pub fn delete_pass(&self, id: i64) -> Res<()> {
        let n = self.conn.execute(
            "UPDATE pass SET deleted=1, active=0, updated_at=? WHERE id=? AND deleted=0",
            params![now_iso(), id],
        )?;
        if n == 0 {
            return Err(AppError::not_found("通行证不存在"));
        }
        Ok(())
    }

    /// 启动时补齐当前月所有活跃通行证的发生日（只处理本月；幂等）。
    pub fn ensure_passes(&self) -> Res<usize> {
        let month = current_month();
        if self.is_closed(&month)? {
            return Ok(0);
        }
        let ids: Vec<i64> = {
            let mut stmt = self
                .conn
                .prepare("SELECT id FROM pass WHERE active=1 AND deleted=0 ORDER BY id")?;
            let rows = stmt
                .query_map([], |r| r.get::<_, i64>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };
        let mut n = 0usize;
        for id in ids {
            n += self.generate_pass_month(id, &month, None)?;
        }
        Ok(n)
    }

    fn generate_pass_month(&self, pass_id: i64, month: &str, min_date: Option<&str>) -> Res<usize> {
        let row = match self.pass_row(pass_id)? {
            Some(r) => r,
            None => return Ok(0),
        };
        if row.deleted || !row.active || self.is_closed(month)? {
            return Ok(0);
        }
        let acc = self.account(&row.account_id)?;
        if acc.archived {
            return Ok(0);
        }
        let pool = Pool::parse(&row.pool).unwrap_or(Pool::Recurring);
        self.ensure_period(month)?;
        let dates: Vec<String> = pass_dates(&row.schedule, &row.schedule_arg, &row.start_date, month)
            .into_iter()
            .filter(|d| min_date.map_or(true, |m| d.as_str() >= m))
            .collect();
        let mut created = 0usize;
        for d in dates {
            let exists: i64 = self.conn.query_row(
                "SELECT COUNT(*) FROM pass_occurrence WHERE pass_id=? AND occurrence_date=?",
                params![pass_id, d],
                |r| r.get(0),
            )?;
            if exists > 0 {
                continue;
            }
            let event_id = self.insert_event(&EventDraft {
                kind: "accrual".into(),
                direction: "expense".into(),
                accrual_date: d.clone(),
                budget_month: month.to_string(),
                amount: row.amount,
                account_id: Some(row.account_id.clone()),
                pool: Some(pool.as_str().into()),
                title: Some(row.name.clone()),
                note: row.note.clone(),
                status: Some("estimated".into()),
                meta: Some(
                    serde_json::json!({ "passId": pass_id, "passDate": d }).to_string(),
                ),
                ..Default::default()
            })?;
            self.post(&event_id, &row.account_id, pool, month, -row.amount, "expense")?;
            let ob_id = new_id();
            let now = now_iso();
            self.conn.execute(
                "INSERT INTO obligation(id,event_id,account_id,kind,due_month,due_date,amount,
                                        paid_amount,pool,status,note,created_at,updated_at)
                 VALUES (?,?,?,'accrual',?,?,?,0,?,'pending',?,?,?)",
                params![
                    ob_id,
                    event_id,
                    row.account_id,
                    month,
                    d,
                    row.amount,
                    pool.as_str(),
                    row.note,
                    now,
                    now
                ],
            )?;
            self.conn.execute(
                "INSERT INTO pass_occurrence(pass_id,occurrence_date,event_id,obligation_id,created_at)
                 VALUES (?,?,?,?,?)",
                params![pass_id, d, event_id, ob_id, now],
            )?;
            created += 1;
        }
        Ok(created)
    }
}

//! Map parsed email records to DWIM payloads.
//!
//! Email input is human-oriented (yuan, account names, Chinese aliases); DWIM and the
//! ledger engine expect camelCase payloads with account IDs and amounts in cents.
//! Validation here is strict enough that a bad row fails with a readable message, while
//! the final business checks (grading, budget months, closed periods, …) still happen
//! when the user confirms in DWIM.

use std::collections::BTreeMap;

use chrono::NaiveDate;
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};

use crate::domain::{month_add, month_of, Pool};
use crate::mail::protocol::RawRecord;

#[derive(Debug, Clone)]
pub struct MappedItem {
    pub kind: String,
    pub tag: String,
    pub payload: Value,
}

#[derive(Debug, Default)]
pub struct MapOutcome {
    pub items: Vec<MappedItem>,
    pub errors: Vec<String>,
}

struct Acc {
    id: String,
    name: String,
    archived: bool,
}

fn f<'a>(rec: &'a RawRecord, key: &str) -> Option<&'a str> {
    rec.fields
        .get(key)
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
}

fn parse_money(raw: &str) -> Result<i64, String> {
    let mut s = raw.trim().replace([',', '，'], "");
    s = s.trim().to_string();
    let mut negative = false;
    if let Some(rest) = s.strip_prefix('-') {
        negative = true;
        s = rest.trim().to_string();
    } else if let Some(rest) = s.strip_prefix('+') {
        s = rest.trim().to_string();
    }
    if let Some(rest) = s
        .strip_prefix('¥')
        .or_else(|| s.strip_prefix('￥'))
        .or_else(|| s.strip_prefix('$'))
    {
        s = rest.trim().to_string();
    }
    if s.is_empty() {
        return Err("金额为空".into());
    }
    let mut parts = s.split('.');
    let int_part = parts.next().unwrap_or("");
    let frac_part = parts.next().unwrap_or("");
    if parts.next().is_some() {
        return Err(format!("金额格式无效：{raw}"));
    }
    if int_part.is_empty() || !int_part.chars().all(|c| c.is_ascii_digit()) {
        return Err(format!("金额格式无效：{raw}"));
    }
    if frac_part.len() > 2 || !frac_part.chars().all(|c| c.is_ascii_digit()) {
        return Err(format!("金额最多保留两位小数：{raw}"));
    }
    let whole: i64 = int_part.parse().map_err(|_| format!("金额过大：{raw}"))?;
    let mut frac = frac_part.to_string();
    while frac.len() < 2 {
        frac.push('0');
    }
    let frac_val: i64 = if frac.is_empty() {
        0
    } else {
        frac.parse().map_err(|_| format!("金额格式无效：{raw}"))?
    };
    let cents = whole
        .checked_mul(100)
        .and_then(|v| v.checked_add(frac_val))
        .ok_or_else(|| format!("金额过大：{raw}"))?;
    Ok(if negative { -cents } else { cents })
}

fn money_field(rec: &RawRecord, key: &str, label: &str) -> Result<Option<i64>, String> {
    match f(rec, key) {
        Some(v) => parse_money(v)
            .map(Some)
            .map_err(|e| format!("{label}：{e}")),
        None => Ok(None),
    }
}

fn req_money(rec: &RawRecord, key: &str, label: &str, allow_negative: bool) -> Result<i64, String> {
    let raw = f(rec, key).ok_or_else(|| format!("缺少{label}"))?;
    let cents = parse_money(raw).map_err(|e| format!("{label}：{e}"))?;
    if !allow_negative && cents <= 0 {
        return Err(format!("{label}必须大于 0"));
    }
    Ok(cents)
}

fn money(rec: &RawRecord, key: &str, label: &str) -> Result<Option<i64>, String> {
    let v = money_field(rec, key, label)?;
    if let Some(c) = v {
        if c < 0 {
            return Err(format!("{label}不能为负数"));
        }
    }
    Ok(v)
}

fn int_field(rec: &RawRecord, key: &str, label: &str) -> Result<Option<i64>, String> {
    let raw = match f(rec, key) {
        Some(v) => v,
        None => return Ok(None),
    };
    if let Ok(v) = raw.trim().parse::<i64>() {
        return Ok(Some(v));
    }
    if let Ok(v) = raw.trim().parse::<f64>() {
        if v.is_finite() && v.fract() == 0.0 {
            return Ok(Some(v as i64));
        }
    }
    Err(format!("{label}应为整数：{raw}"))
}

fn opt_int(rec: &RawRecord, key: &str, label: &str) -> Result<Option<i64>, String> {
    let v = int_field(rec, key, label)?;
    if let Some(n) = v {
        if n < 0 {
            return Err(format!("{label}不能为负数"));
        }
    }
    Ok(v)
}

fn parse_date(raw: &str) -> Option<String> {
    let v = raw.trim();
    let d = NaiveDate::parse_from_str(v, "%Y-%m-%d").ok()?;
    if d.format("%Y-%m-%d").to_string() == v {
        Some(v.to_string())
    } else {
        None
    }
}

fn parse_month(raw: &str) -> Option<String> {
    let v = raw.trim();
    if v.len() != 7 || !v.as_bytes().get(4).is_some_and(|b| *b == b'-') {
        return None;
    }
    let d = NaiveDate::parse_from_str(&format!("{v}-01"), "%Y-%m-%d").ok()?;
    if d.format("%Y-%m").to_string() == v {
        Some(v.to_string())
    } else {
        None
    }
}

fn req_date(rec: &RawRecord) -> Result<String, String> {
    let raw = f(rec, "date").unwrap_or("");
    if raw.is_empty() {
        let d = crate::domain::today();
        return Ok(d);
    }
    parse_date(raw).ok_or_else(|| format!("日期格式应为 YYYY-MM-DD：{raw}"))
}

fn req_month(rec: &RawRecord, key: &str, default: &str, label: &str) -> Result<String, String> {
    let raw = f(rec, key);
    let raw = raw.filter(|v| !v.is_empty()).unwrap_or(default);
    parse_month(raw).ok_or_else(|| format!("{label}格式应为 YYYY-MM：{raw}"))
}

fn parse_pool(raw: &str) -> Option<Pool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "recurring" | "regular" | "规律" | "规律预算" => Some(Pool::Recurring),
        "oneoff" | "one-off" | "one_off" | "一次性" | "一次性预算" => Some(Pool::OneOff),
        _ => None,
    }
}

fn pool_or(rec: &RawRecord, key: &str, default: Pool) -> Result<Pool, String> {
    match f(rec, key) {
        None => Ok(default),
        Some(raw) => parse_pool(raw).ok_or_else(|| format!("预算池应为 recurring / oneoff：{raw}")),
    }
}

fn resolve_account(conn: &Connection, raw: &str) -> Result<Acc, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("缺少账户".into());
    }
    let by_id: Option<Acc> = conn
        .query_row(
            "SELECT id,name,archived FROM account WHERE id=?",
            [raw],
            |r| {
                Ok(Acc {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    archived: r.get::<_, i64>(2)? != 0,
                })
            },
        )
        .optional()
        .map_err(|e| format!("读取账户失败：{e}"))?;
    let acc = if let Some(a) = by_id {
        a
    } else {
        let mut stmt = conn
            .prepare("SELECT id,name,archived FROM account WHERE name=? ORDER BY sort,id")
            .map_err(|e| format!("读取账户失败：{e}"))?;
        let rows = stmt
            .query_map([raw], |r| {
                Ok(Acc {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    archived: r.get::<_, i64>(2)? != 0,
                })
            })
            .map_err(|e| format!("读取账户失败：{e}"))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| format!("读取账户失败：{e}"))?;
        if rows.is_empty() {
            return Err(format!("账户不存在：{raw}"));
        }
        // Archived accounts are history: when a user keeps an old archived "日常" next to a
        // new active "日常", the name is not ambiguous for new entries. Only multiple
        // *active* accounts with the same name need an explicit ID.
        let active: Vec<Acc> = rows.into_iter().filter(|a| !a.archived).collect();
        if active.is_empty() {
            return Err(format!("账户「{raw}」已归档，不能记账"));
        }
        if active.len() == 1 {
            active.into_iter().next().unwrap()
        } else {
            let ids: Vec<&str> = active.iter().map(|a| a.id.as_str()).collect();
            return Err(format!(
                "存在多个同名未归档账户「{raw}」（{}），请改用账户 ID（可在「账户」页复制）",
                ids.join("、")
            ));
        }
    };
    if acc.archived {
        return Err(format!("账户「{}」已归档，不能记账", acc.name));
    }
    Ok(acc)
}

fn account_for(conn: &Connection, rec: &RawRecord, key: &str, label: &str) -> Result<Acc, String> {
    let raw = f(rec, key).ok_or_else(|| format!("缺少{label}"))?;
    resolve_account(conn, raw)
}

fn tag_for(rec: &RawRecord) -> String {
    rec.tag
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or("未分类")
        .chars()
        .take(120)
        .collect()
}

fn parse_income_kind(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "regular" | "规律" | "规律收入" => Some("regular"),
        "oneoff" | "one-off" | "一次性" | "一次性收入" => Some("oneoff"),
        _ => None,
    }
}

fn parse_lines(raw: &str) -> Result<Vec<Value>, String> {
    let val: Value =
        serde_json::from_str(raw).map_err(|e| format!("明细 lines 不是合法 JSON：{e}"))?;
    let arr = val
        .as_array()
        .ok_or_else(|| "明细 lines 应为数组".to_string())?;
    if arr.is_empty() {
        return Ok(Vec::new());
    }
    if arr.len() > 500 {
        return Err("明细 lines 最多 500 项".into());
    }
    let mut out = Vec::with_capacity(arr.len());
    for (i, item) in arr.iter().enumerate() {
        let obj = item
            .as_object()
            .ok_or_else(|| format!("明细 lines 第 {} 项应为对象", i + 1))?;
        let kind = obj
            .get("kind")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_else(|| "item".to_string());
        if kind != "item" && kind != "fee" {
            return Err(format!("明细 lines 第 {} 项 kind 应为 item/fee", i + 1));
        }
        let name = obj
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("明细 lines 第 {} 项缺少 name", i + 1))?;
        let qty = match obj.get("qty") {
            None | Some(Value::Null) => 1.0,
            Some(Value::Number(n)) => n
                .as_f64()
                .filter(|v| v.is_finite() && *v > 0.0)
                .ok_or_else(|| format!("明细 lines 第 {} 项 qty 应为正数", i + 1))?,
            Some(Value::String(s)) => s
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite() && *v > 0.0)
                .ok_or_else(|| format!("明细 lines 第 {} 项 qty 应为正数", i + 1))?,
            _ => return Err(format!("明细 lines 第 {} 项 qty 类型无效", i + 1)),
        };
        if qty > 100_000.0 {
            return Err(format!(
                "明细 lines 第 {} 项 qty 过大（上限 100000）",
                i + 1
            ));
        }
        let unit_price_cents = match obj.get("unitPrice") {
            None | Some(Value::Null) => 0i64,
            Some(Value::Number(n)) => parse_money(&n.to_string())
                .map_err(|e| format!("明细 lines 第 {} 项 unitPrice：{e}", i + 1))?,
            Some(Value::String(s)) => {
                parse_money(s).map_err(|e| format!("明细 lines 第 {} 项 unitPrice：{e}", i + 1))?
            }
            _ => return Err(format!("明细 lines 第 {} 项 unitPrice 类型无效", i + 1)),
        };
        if unit_price_cents < 0 {
            return Err(format!("明细 lines 第 {} 项 unitPrice 不能为负数", i + 1));
        }
        if unit_price_cents > 1_000_000_000 {
            return Err(format!(
                "明细 lines 第 {} 项 unitPrice 过大（上限 10000000 元）",
                i + 1
            ));
        }
        out.push(json!({
            "kind": kind,
            "name": name,
            "qty": qty,
            "unitPrice": unit_price_cents,
        }));
    }
    Ok(out)
}

fn map_spot(conn: &Connection, rec: &RawRecord) -> Result<(String, Value), String> {
    let acc = account_for(conn, rec, "account", "账户")?;
    let amount = req_money(rec, "amount", "金额", false)?;
    let pool = pool_or(rec, "pool", Pool::Recurring)?;
    let date = req_date(rec)?;
    let budget_month = req_month(rec, "budgetMonth", &month_of(&date), "预算归属月")?;
    let market_price = money(rec, "marketPrice", "市场均价")?;
    let usage_months = opt_int(rec, "usageMonths", "使用时长")?;
    Ok((
        "spot".into(),
        json!({
            "accountId": acc.id,
            "amount": amount,
            "pool": pool.as_str(),
            "accrualDate": date,
            "budgetMonth": budget_month,
            "tag": "auto",
            "title": f(rec, "title"),
            "reason": f(rec, "reason"),
            "urgency": f(rec, "urgency"),
            "marketPrice": market_price,
            "expectedEffect": f(rec, "expectedEffect"),
            "usageMonths": usage_months,
            "necessity": f(rec, "necessity"),
            "purpose": f(rec, "purpose"),
            "note": f(rec, "note"),
        }),
    ))
}

fn map_accrual(conn: &Connection, rec: &RawRecord) -> Result<(String, Value), String> {
    let acc = account_for(conn, rec, "account", "账户")?;
    let amount = req_money(rec, "amount", "金额", false)?;
    let pool = pool_or(rec, "pool", Pool::OneOff)?;
    let date = req_date(rec)?;
    let budget_month = req_month(rec, "budgetMonth", &month_of(&date), "预算归属月")?;
    Ok((
        "accrual".into(),
        json!({
            "accountId": acc.id,
            "amount": amount,
            "pool": pool.as_str(),
            "accrualDate": date,
            "budgetMonth": budget_month,
            "title": f(rec, "title"),
            "reason": f(rec, "reason"),
            "note": f(rec, "note"),
        }),
    ))
}

fn map_transfer(conn: &Connection, rec: &RawRecord) -> Result<(String, Value), String> {
    let from = account_for(conn, rec, "fromAccount", "转出账户")?;
    let to = account_for(conn, rec, "toAccount", "转入账户")?;
    let amount = req_money(rec, "amount", "金额", false)?;
    let from_pool = pool_or(rec, "fromPool", Pool::Recurring)?;
    let to_pool = pool_or(rec, "toPool", Pool::OneOff)?;
    let date = req_date(rec)?;
    if from.id == to.id && from_pool == to_pool {
        return Err("转出与转入完全相同，没有意义".into());
    }
    if from_pool == Pool::OneOff && to_pool == Pool::Recurring {
        return Err("一次性预算不可转回规律预算（不可再生资源不得再生）".into());
    }
    Ok((
        "transfer".into(),
        json!({
            "fromAccountId": from.id,
            "toAccountId": to.id,
            "amount": amount,
            "fromPool": from_pool.as_str(),
            "toPool": to_pool.as_str(),
            "date": date,
            "note": f(rec, "note"),
        }),
    ))
}

fn map_income(conn: &Connection, rec: &RawRecord) -> Result<(String, Value), String> {
    let acc = account_for(conn, rec, "account", "账户")?;
    let amount = req_money(rec, "amount", "金额", false)?;
    let date = req_date(rec)?;
    let kind_raw = f(rec, "incomeKind");
    let kind = match kind_raw {
        Some(v) => Some(
            parse_income_kind(v).ok_or_else(|| format!("收入类型应为 regular / oneoff：{v}"))?,
        ),
        None => None,
    };
    let explicit_pool = match f(rec, "pool") {
        Some(v) => {
            Some(parse_pool(v).ok_or_else(|| format!("预算池应为 recurring / oneoff：{v}"))?)
        }
        None => None,
    };
    let (income_kind, pool) = match kind {
        Some("oneoff") => {
            if let Some(p) = explicit_pool {
                if p != Pool::OneOff {
                    return Err("一次性收入只能进入一次性预算".into());
                }
            }
            ("oneoff", Pool::OneOff)
        }
        Some("regular") => ("regular", explicit_pool.unwrap_or(Pool::Recurring)),
        Some(_) => unreachable!(),
        None => {
            let p = explicit_pool.unwrap_or(Pool::Recurring);
            (
                if p == Pool::OneOff {
                    "oneoff"
                } else {
                    "regular"
                },
                p,
            )
        }
    };
    Ok((
        "income".into(),
        json!({
            "accountId": acc.id,
            "amount": amount,
            "pool": pool.as_str(),
            "incomeKind": income_kind,
            "date": date,
            "title": f(rec, "title"),
            "note": f(rec, "note"),
        }),
    ))
}

fn map_opening(conn: &Connection, rec: &RawRecord) -> Result<(String, Value), String> {
    let acc = account_for(conn, rec, "account", "账户")?;
    let amount = req_money(rec, "amount", "金额", true)?;
    let pool = pool_or(rec, "pool", Pool::OneOff)?;
    let date = req_date(rec)?;
    Ok((
        "opening".into(),
        json!({
            "accountId": acc.id,
            "pool": pool.as_str(),
            "amount": amount,
            "date": date,
            "note": f(rec, "note"),
        }),
    ))
}

fn map_realize(conn: &Connection, rec: &RawRecord) -> Result<(String, Value), String> {
    let acc = account_for(conn, rec, "account", "账户")?;
    let amount = req_money(rec, "amount", "金额", false)?;
    let date = req_date(rec)?;
    let month = req_month(rec, "month", &month_of(&date), "预算月")?;
    Ok((
        "realize".into(),
        json!({
            "accountId": acc.id,
            "month": month,
            "amount": amount,
            "date": date,
            "note": f(rec, "note"),
        }),
    ))
}

fn map_futures(conn: &Connection, rec: &RawRecord) -> Result<(String, Value), String> {
    let acc = account_for(conn, rec, "account", "定金账户")?;
    let balance_acc = match f(rec, "balanceAccount") {
        Some(v) => resolve_account(conn, v)?,
        None => Acc {
            id: acc.id.clone(),
            name: acc.name.clone(),
            archived: acc.archived,
        },
    };
    let pool = pool_or(rec, "pool", Pool::OneOff)?;
    let balance_pool = pool_or(rec, "balancePool", Pool::OneOff)?;
    let date = req_date(rec)?;
    let balance_month = req_month(
        rec,
        "balanceMonth",
        &month_add(&month_of(&date), 1),
        "尾款月",
    )?;
    let title = f(rec, "title").ok_or_else(|| "缺少商品名 title".to_string())?;
    let deposit = money(rec, "deposit", "定金")?.unwrap_or(0);
    let lines = match f(rec, "lines") {
        Some(raw) => parse_lines(raw)?,
        None => Vec::new(),
    };
    let has_lines = !lines.is_empty();
    let total_value: Option<i64> = if has_lines {
        let mut sum: i64 = 0;
        for l in &lines {
            let qty = l.get("qty").and_then(|v| v.as_f64()).unwrap_or(1.0);
            let unit = l.get("unitPrice").and_then(|v| v.as_i64()).unwrap_or(0);
            let amount_f = qty * unit as f64;
            if !amount_f.is_finite() || amount_f < 0.0 || amount_f > i64::MAX as f64 {
                return Err("明细金额过大或无效".into());
            }
            sum = sum
                .checked_add(amount_f.round() as i64)
                .ok_or_else(|| "订单总额过大".to_string())?;
        }
        if sum <= 0 {
            return Err("订单总额（由明细汇总）必须大于 0".into());
        }
        if deposit > sum {
            return Err("定金不能超过订单总额".into());
        }
        None
    } else {
        let total = req_money(rec, "total", "订单总额", false)?;
        if deposit > total {
            return Err("定金不能超过订单总额".into());
        }
        Some(total)
    };
    let original_total = money(rec, "originalTotal", "原币金额")?;
    let order_deadline = match f(rec, "orderDeadline") {
        Some(raw) => {
            Some(parse_date(raw).ok_or_else(|| format!("截单日格式应为 YYYY-MM-DD：{raw}"))?)
        }
        None => None,
    };
    let market_price = money(rec, "marketPrice", "市场均价")?;
    let usage_months = opt_int(rec, "usageMonths", "使用时长")?;
    Ok((
        "futures".into(),
        json!({
            "accountId": acc.id,
            "pool": pool.as_str(),
            "balanceAccountId": balance_acc.id,
            "balancePool": balance_pool.as_str(),
            "total": total_value,
            "deposit": deposit,
            "accrualDate": date,
            "balanceMonth": balance_month,
            "tag": "auto",
            "title": title,
            "vendorName": f(rec, "vendorName"),
            "vendorId": null,
            "lines": if has_lines { Some(&lines) } else { None },
            "currency": f(rec, "currency"),
            "fxRate": f(rec, "fxRate"),
            "originalTotal": original_total,
            "orderDeadline": order_deadline,
            "reason": f(rec, "reason"),
            "urgency": f(rec, "urgency"),
            "marketPrice": market_price,
            "expectedEffect": f(rec, "expectedEffect"),
            "usageMonths": usage_months,
            "necessity": f(rec, "necessity"),
            "purpose": f(rec, "purpose"),
            "note": f(rec, "note"),
        }),
    ))
}

fn map_one(conn: &Connection, rec: &RawRecord) -> Result<MappedItem, String> {
    let kind = rec
        .kind
        .as_deref()
        .unwrap_or("spot")
        .trim()
        .to_ascii_lowercase();
    let (kind, payload) = match kind.as_str() {
        "spot" | "现货" | "消费" | "支出" => map_spot(conn, rec)?,
        "accrual" | "计提" => map_accrual(conn, rec)?,
        "transfer" | "转账" => map_transfer(conn, rec)?,
        "income" | "收入" => map_income(conn, rec)?,
        "opening" | "期初" => map_opening(conn, rec)?,
        "realize" | "兑现" => map_realize(conn, rec)?,
        "futures" | "期货" => map_futures(conn, rec)?,
        other => return Err(format!("不支持的 kind：{other}")),
    };
    Ok(MappedItem {
        kind,
        tag: tag_for(rec),
        payload,
    })
}

/// Map all raw records. Invalid rows are skipped and reported; valid rows are kept.
pub fn map_records(conn: &Connection, records: &[RawRecord]) -> MapOutcome {
    let mut out = MapOutcome::default();
    for rec in records {
        match map_one(conn, rec) {
            Ok(item) => out.items.push(item),
            Err(e) => out.errors.push(format!("{}：{e}", rec.origin)),
        }
    }
    out
}

/// Build a map of raw fields for tests / debugging (not used by the sync path).
#[allow(dead_code)]
pub fn debug_fields(fields: &BTreeMap<String, String>) -> String {
    fields
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(" | ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use crate::mail::protocol::RawRecord;

    fn rec(kind: &str, pairs: &[(&str, &str)]) -> RawRecord {
        let mut fields = BTreeMap::new();
        for (k, v) in pairs {
            fields.insert((*k).to_string(), (*v).to_string());
        }
        RawRecord {
            kind: Some(kind.to_string()),
            tag: Some("餐饮".into()),
            fields,
            origin: "测试".into(),
        }
    }

    fn setup() -> Connection {
        let conn = db::open_memory().unwrap();
        db::setup_defaults(&conn).unwrap();
        conn
    }

    #[test]
    fn maps_spot_name_to_id_and_yuan_to_cents() {
        let conn = setup();
        let out = map_records(
            &conn,
            &[rec(
                "spot",
                &[
                    ("date", "2026-12-22"),
                    ("account", "日常卡"),
                    ("pool", "recurring"),
                    ("amount", "35.5"),
                    ("title", "午饭"),
                    ("reason", "吃饭"),
                    ("marketPrice", "40"),
                    ("usageMonths", "1"),
                ],
            )],
        );
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert_eq!(out.items.len(), 1);
        let it = &out.items[0];
        assert_eq!(it.kind, "spot");
        assert_eq!(it.tag, "餐饮");
        assert_eq!(it.payload["accountId"], "acc_daily");
        assert_eq!(it.payload["amount"], 3550);
        assert_eq!(it.payload["accrualDate"], "2026-12-22");
        assert_eq!(it.payload["budgetMonth"], "2026-12");
        assert_eq!(it.payload["marketPrice"], 4000);
        assert_eq!(it.payload["usageMonths"], 1);
        assert_eq!(it.payload["title"], "午饭");
    }

    #[test]
    fn defaults_and_per_kind_payloads() {
        let conn = setup();
        let out = map_records(
            &conn,
            &[
                rec("accrual", &[("account", "acc_daily"), ("amount", "100")]),
                rec(
                    "transfer",
                    &[
                        ("date", "2026-12-22"),
                        ("fromAccount", "日常卡"),
                        ("toAccount", "储备卡"),
                        ("amount", "50"),
                        ("fromPool", "recurring"),
                        ("toPool", "oneoff"),
                    ],
                ),
                rec(
                    "income",
                    &[
                        ("date", "2026-12-22"),
                        ("account", "日常卡"),
                        ("amount", "1000"),
                        ("incomeKind", "oneoff"),
                    ],
                ),
                rec(
                    "opening",
                    &[
                        ("date", "2026-12-22"),
                        ("account", "日常卡"),
                        ("amount", "-20.5"),
                    ],
                ),
                rec(
                    "realize",
                    &[
                        ("date", "2026-12-22"),
                        ("account", "日常卡"),
                        ("amount", "500"),
                        ("month", "2026-12"),
                    ],
                ),
            ],
        );
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert_eq!(out.items.len(), 5);
        assert_eq!(out.items[0].payload["pool"], "oneoff");
        assert_eq!(out.items[1].payload["fromAccountId"], "acc_daily");
        assert_eq!(out.items[1].payload["toAccountId"], "acc_reserve");
        assert_eq!(out.items[2].payload["pool"], "oneoff");
        assert_eq!(out.items[2].payload["incomeKind"], "oneoff");
        assert_eq!(out.items[3].payload["amount"], -2050);
        assert_eq!(out.items[4].payload["month"], "2026-12");
    }

    #[test]
    fn invalid_rows_are_reported_without_dropping_valid_rows() {
        let conn = setup();
        let out = map_records(
            &conn,
            &[
                rec("spot", &[("account", "不存在"), ("amount", "10")]),
                rec("spot", &[("account", "日常卡"), ("amount", "10")]),
                rec("spot", &[("account", "日常卡"), ("amount", "-1")]),
                rec("spot", &[("account", "日常卡"), ("amount", "1.234")]),
                rec(
                    "transfer",
                    &[
                        ("fromAccount", "日常卡"),
                        ("toAccount", "储备卡"),
                        ("amount", "10"),
                        ("fromPool", "oneoff"),
                        ("toPool", "recurring"),
                    ],
                ),
            ],
        );
        assert_eq!(out.items.len(), 1);
        assert_eq!(out.errors.len(), 4);
        assert!(out.errors[0].contains("账户不存在"));
    }

    #[test]
    fn futures_with_lines_and_without() {
        let conn = setup();
        let mut a = rec(
            "futures",
            &[
                ("date", "2026-12-22"),
                ("account", "日常卡"),
                ("balanceAccount", "储备卡"),
                ("title", "手办"),
                ("deposit", "100"),
                ("balanceMonth", "2027-01"),
                (
                    "lines",
                    r#"[{"kind":"item","name":"手办","qty":2,"unitPrice":250},{"kind":"fee","name":"运费","unitPrice":20}]"#,
                ),
            ],
        );
        a.tag = None;
        let out = map_records(&conn, &[a]);
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        let it = &out.items[0];
        assert_eq!(it.kind, "futures");
        assert_eq!(it.tag, "未分类");
        assert_eq!(it.payload["accountId"], "acc_daily");
        assert_eq!(it.payload["balanceAccountId"], "acc_reserve");
        assert_eq!(it.payload["total"], Value::Null);
        assert_eq!(it.payload["deposit"], 10000);
        assert_eq!(it.payload["lines"].as_array().unwrap().len(), 2);
        assert_eq!(it.payload["lines"][0]["unitPrice"], 25000);
        assert_eq!(it.payload["balanceMonth"], "2027-01");

        let b = rec(
            "futures",
            &[
                ("account", "日常卡"),
                ("title", "订单"),
                ("deposit", "0"),
                ("total", "500"),
            ],
        );
        let out = map_records(&conn, &[b]);
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert_eq!(out.items[0].payload["total"], 50000);
        assert_eq!(out.items[0].payload["balanceMonth"], "2027-01"); // default: month after date (today + 1)
    }

    #[test]
    fn rejects_bad_transfer_and_income_combinations() {
        let conn = setup();
        let out = map_records(
            &conn,
            &[
                rec(
                    "transfer",
                    &[
                        ("fromAccount", "日常卡"),
                        ("toAccount", "日常卡"),
                        ("amount", "10"),
                        ("fromPool", "recurring"),
                        ("toPool", "recurring"),
                    ],
                ),
                rec(
                    "income",
                    &[
                        ("account", "日常卡"),
                        ("amount", "10"),
                        ("pool", "recurring"),
                        ("incomeKind", "oneoff"),
                    ],
                ),
            ],
        );
        assert_eq!(out.items.len(), 0);
        assert_eq!(out.errors.len(), 2);
    }

    #[test]
    fn rejects_absurd_futures_line_values() {
        let conn = setup();
        let huge_qty = rec(
            "futures",
            &[
                ("account", "日常卡"),
                ("title", "订单"),
                ("deposit", "0"),
                (
                    "lines",
                    r#"[{"kind":"item","name":"x","qty":1e30,"unitPrice":100}]"#,
                ),
            ],
        );
        let out = map_records(&conn, &[huge_qty]);
        assert!(out.items.is_empty());
        assert!(out.errors[0].contains("qty 过大"), "{:?}", out.errors);

        let huge_price = rec(
            "futures",
            &[
                ("account", "日常卡"),
                ("title", "订单"),
                ("deposit", "0"),
                (
                    "lines",
                    r#"[{"kind":"item","name":"x","qty":1,"unitPrice":999999999999}]"#,
                ),
            ],
        );
        let out = map_records(&conn, &[huge_price]);
        assert!(out.items.is_empty());
        assert!(out.errors[0].contains("unitPrice 过大"), "{:?}", out.errors);
    }

    #[test]
    fn name_resolution_ignores_archived_duplicates_and_lists_active_ids() {
        let conn = setup();
        // A real-world pattern: keep the archived old account next to the active new one.
        conn.execute(
            "INSERT INTO account(id,name,kind,currency,sort,archived,created_at)
             VALUES ('old_daily','日常卡','bank','CNY',99,1,'x')",
            [],
        )
        .unwrap();
        let out = map_records(
            &conn,
            &[rec(
                "spot",
                &[("date", "2026-12-22"), ("account", "日常卡"), ("amount", "10")],
            )],
        );
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert_eq!(out.items[0].payload["accountId"], "acc_daily");

        // Two *active* same-name accounts are genuinely ambiguous; the error must list the
        // IDs so the user can pick one (and the Accounts page now shows/copies IDs).
        conn.execute(
            "INSERT INTO account(id,name,kind,currency,sort,archived,created_at)
             VALUES ('new_daily','日常卡','bank','CNY',98,0,'x')",
            [],
        )
        .unwrap();
        let out = map_records(
            &conn,
            &[rec(
                "spot",
                &[("date", "2026-12-22"), ("account", "日常卡"), ("amount", "10")],
            )],
        );
        assert!(out.items.is_empty());
        assert!(out.errors[0].contains("多个同名未归档账户"), "{:?}", out.errors);
        assert!(out.errors[0].contains("acc_daily"));
        assert!(out.errors[0].contains("new_daily"));

        // Explicit ID still picks the right active account despite the duplicate name.
        let out = map_records(
            &conn,
            &[rec(
                "spot",
                &[("date", "2026-12-22"), ("account", "new_daily"), ("amount", "10")],
            )],
        );
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert_eq!(out.items[0].payload["accountId"], "new_daily");
    }
}

use crate::domain::{AppError, Res};
use rusqlite::Connection;
use std::path::{Path, PathBuf};

pub const SCHEMA_VERSION: i64 = 1;

/// 数据模型状态版本：每条状态迁移对应一个版本字符串。
/// 版本格式：`<发行版本>-<日期>-<变更名>`，例如 `0.4.0-20261222-stateversion`。
/// 列表必须按时间顺序追加；当前状态 = 最后一条。
pub struct StateMigration {
    pub version: &'static str,
    pub note: &'static str,
    pub sql: &'static str,
}

pub const STATE_MIGRATIONS: &[StateMigration] = &[
    StateMigration {
        version: "0.4.0-20261222-stateversion",
        note: "引入 state_version 表，记录数据模型状态版本",
        sql: include_str!("../migrations/0002_state_version.sql"),
    },
    StateMigration {
        version: "0.4.0-20261222-pass",
        note: "引入通行证（pass）与计提实例（pass_occurrence）表",
        sql: include_str!("../migrations/0003_pass.sql"),
    },
    StateMigration {
        version: "0.5.0-20261222-mail",
        note: "引入邮件同步暂存（mail_message / mail_item）、提醒与后台状态表",
        sql: include_str!("../migrations/0004_mail.sql"),
    },
    StateMigration {
        version: "0.5.0-20261222-mail-claim",
        note: "邮件提醒占位增加 claim_token（重建 mail_reminder，兼容已应用旧 0004 的库）",
        sql: include_str!("../migrations/0005_mail_claim.sql"),
    },
];

pub const CURRENT_STATE_VERSION: &str = "0.5.0-20261222-mail-claim";

pub fn open(path: &Path) -> Res<Connection> {
    let conn = Connection::open(path)?;
    // The mail worker/ticker/sync commands use their own connections; wait briefly for a
    // competing writer instead of failing immediately with "database is locked".
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    migrate(&conn, Some(path))?;
    Ok(conn)
}

pub fn open_memory() -> Res<Connection> {
    let conn = Connection::open_in_memory()?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    migrate(&conn, None)?;
    Ok(conn)
}

pub fn migrate(conn: &Connection, db_path: Option<&Path>) -> Res<()> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    let fresh = version < 1;
    if fresh {
        conn.execute_batch("BEGIN;")?;
        let result = (|| -> Res<()> {
            conn.execute_batch(include_str!("../migrations/0001_init.sql"))?;
            seed(conn)?;
            conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            Ok(())
        })();
        match result {
            Ok(()) => conn.execute_batch("COMMIT;")?,
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK;");
                return Err(e);
            }
        }
    }
    apply_state_migrations(conn, db_path, fresh)?;
    Ok(())
}

/// 读取已应用的最新 stateversion（state_version 表不存在时视为最早版本）。
fn current_state_version(conn: &Connection) -> Res<Option<String>> {
    let exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='state_version'",
        [],
        |r| r.get(0),
    )?;
    if exists == 0 {
        return Ok(None);
    }
    let v: Option<String> = conn
        .query_row(
            "SELECT version FROM state_version ORDER BY id DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .ok();
    Ok(v)
}

fn backup_before_migration(conn: &Connection, db_path: &Path) -> Res<PathBuf> {
    // 先把 WAL 合并进主库，保证备份是完整快照
    let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    let ts = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let backup = PathBuf::from(format!("{}.pre-migration-{ts}", db_path.display()));
    std::fs::copy(db_path, &backup)
        .map_err(|e| AppError::internal(format!("迁移前备份失败：{e}")))?;
    Ok(backup)
}

fn apply_state_migrations(conn: &Connection, db_path: Option<&Path>, fresh: bool) -> Res<()> {
    let current = current_state_version(conn)?;
    let from = match &current {
        Some(v) => match STATE_MIGRATIONS.iter().position(|m| m.version == v) {
            Some(i) => i + 1,
            None => {
                return Err(AppError::conflict(format!(
                    "数据库的数据版本（{v}）比当前程序支持的版本（{CURRENT_STATE_VERSION}）更新，请先升级程序。"
                )))
            }
        },
        None => 0,
    };
    let pending = &STATE_MIGRATIONS[from..];
    if pending.is_empty() {
        return Ok(());
    }
    // 老库（非新建）升级前先备份；内存库不备份
    if !fresh {
        if let Some(path) = db_path {
            backup_before_migration(conn, path)?;
        }
    }

    conn.execute_batch("BEGIN;")?;
    let result = (|| -> Res<()> {
        for m in pending {
            conn.execute_batch(m.sql)?;
            conn.execute(
                "INSERT INTO state_version(version, applied_at, note) VALUES (?,?,?)",
                rusqlite::params![m.version, crate::domain::now_iso(), m.note],
            )?;
        }
        Ok(())
    })();
    match result {
        Ok(()) => conn.execute_batch("COMMIT;")?,
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK;");
            return Err(e);
        }
    }
    Ok(())
}

/// 当前 stateversion（供前端展示）。
pub fn state_versions(conn: &Connection) -> Res<Vec<(String, String, Option<String>)>> {
    let exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='state_version'",
        [],
        |r| r.get(0),
    )?;
    if exists == 0 {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "SELECT version, applied_at, note FROM state_version ORDER BY id DESC",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn seed(conn: &Connection) -> Res<()> {
    let now = crate::domain::now_iso();
    conn.execute(
        "INSERT OR REPLACE INTO currency(code,name,symbol,minor_unit,is_base) VALUES
         ('CNY','人民币','¥',2,1), ('JPY','日元','¥',0,0),
         ('USD','美元','$',2,0), ('EUR','欧元','€',2,0), ('GBP','英镑','£',2,0)",
        [],
    )?;

    // 消费分级（分 = 0.01 元）
    let rules: [(&str, &str, i64, Option<i64>, Option<i64>, Option<&str>, &str, i64); 5] = [
        ("essential", "刚需", 0, Some(5000), None, None, "title", 1),
        ("small", "小额", 5000, Some(15000), Some(30), Some("medium"), "title", 2),
        (
            "medium",
            "中等",
            15000,
            Some(50000),
            None,
            None,
            "reason,urgency,market_price",
            3,
        ),
        (
            "large",
            "大额",
            50000,
            Some(150000),
            None,
            None,
            "expected_effect,usage_months",
            4,
        ),
        (
            "equipment",
            "设备",
            150000,
            None,
            None,
            None,
            "necessity,purpose,usage_months",
            5,
        ),
    ];
    for (tag, label, min, max, limit, upgrade, required, sort) in rules {
        conn.execute(
            "INSERT OR REPLACE INTO tag_rule(tag,label,min_amount,max_amount,monthly_limit,upgrade_to,required_fields,sort)
             VALUES (?,?,?,?,?,?,?,?)",
            rusqlite::params![tag, label, min, max, limit, upgrade, required, sort],
        )?;
    }

    for (k, v) in [
        ("base_currency", "CNY"),
        ("safety_cushion", "0"),
        ("forecast_months", "12"),
        ("attachment_max_mb", "20"),
        ("initialized", "0"),
    ] {
        conn.execute(
            "INSERT OR IGNORE INTO settings(key,value) VALUES (?,?)",
            rusqlite::params![k, v],
        )?;
    }
    let _ = now;
    Ok(())
}

/// 首次运行时创建默认账户（仅一次）。
pub fn setup_defaults(conn: &Connection) -> Res<()> {
    let initialized: String =
        conn.query_row("SELECT value FROM settings WHERE key='initialized'", [], |r| {
            r.get(0)
        })?;
    if initialized == "1" {
        return Ok(());
    }
    let now = crate::domain::now_iso();
    let month = crate::domain::current_month();
    let defaults = [
        ("acc_daily", "日常卡", "bank", 500_000i64, 1),
        ("acc_reserve", "储备卡", "reserve", 0, 2),
        ("acc_invest", "投资账户", "investment", 0, 3),
    ];
    for (id, name, kind, quota, sort) in defaults {
        conn.execute(
            "INSERT OR IGNORE INTO account(id,name,kind,currency,sort,archived,created_at)
             VALUES (?,?,?,'CNY',?,0,?)",
            rusqlite::params![id, name, kind, sort, now],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO account_quota(account_id,month,amount,created_at) VALUES (?,?,?,?)",
            rusqlite::params![id, month, quota, now],
        )?;
    }
    conn.execute(
        "UPDATE settings SET value='1' WHERE key='initialized'",
        [],
    )?;
    Ok(())
}

pub fn get_setting(conn: &Connection, key: &str) -> Res<Option<String>> {
    let v = conn
        .query_row("SELECT value FROM settings WHERE key=?", [key], |r| r.get::<_, String>(0))
        .ok();
    Ok(v)
}

pub fn set_setting(conn: &Connection, key: &str, value: &str) -> Res<()> {
    conn.execute(
        "INSERT INTO settings(key,value) VALUES (?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        [key, value],
    )?;
    Ok(())
}

pub fn require_setting(conn: &Connection, key: &str) -> Res<String> {
    get_setting(conn, key)?.ok_or_else(|| AppError::internal(format!("缺少配置项 {key}")))
}

pub fn base_currency(conn: &Connection) -> Res<String> {
    Ok(get_setting(conn, "base_currency")?.unwrap_or_else(|| "CNY".into()))
}

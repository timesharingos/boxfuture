use boxfuture_lib::db;
use std::path::PathBuf;

fn temp_db(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    if dir.exists() {
        std::fs::remove_dir_all(&dir).unwrap();
    }
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("boxfuture.db");
    path
}

#[test]
fn fresh_db_records_state_version() {
    let conn = db::open_memory().unwrap();
    let rows = db::state_versions(&conn).unwrap();
    assert_eq!(rows.len(), db::STATE_MIGRATIONS.len());
    assert_eq!(rows[0].0, db::CURRENT_STATE_VERSION);
    assert_eq!(rows[0].0, "0.4.0-20261222-pass");
    assert_eq!(rows[1].0, "0.4.0-20261222-stateversion");
    assert!(rows[0].2.is_some(), "应有迁移说明");
}

#[test]
fn legacy_db_without_state_version_is_migrated_and_backed_up() {
    let path = temp_db("legacy");
    {
        let conn = db::open(&path).unwrap();
        // 模拟升级前的旧库：没有 state_version 表
        conn.execute_batch("DROP TABLE state_version;").unwrap();
    }

    let conn = db::open(&path).unwrap();
    let rows = db::state_versions(&conn).unwrap();
    assert_eq!(rows.len(), db::STATE_MIGRATIONS.len());
    assert_eq!(rows[0].0, db::CURRENT_STATE_VERSION);

    let dir = path.parent().unwrap();
    let backups: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().contains(".pre-migration-"))
        .collect();
    assert_eq!(backups.len(), 1, "迁移前应生成一份备份");
}

#[test]
fn reopening_migrated_db_is_a_noop() {
    let path = temp_db("reopen");
    let conn1 = db::open(&path).unwrap();
    drop(conn1);
    let conn2 = db::open(&path).unwrap();
    let rows = db::state_versions(&conn2).unwrap();
    assert_eq!(
        rows.len(),
        db::STATE_MIGRATIONS.len(),
        "不应重复记录同一次迁移"
    );
    let dir = path.parent().unwrap();
    let backups: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().contains(".pre-migration-"))
        .collect();
    assert!(backups.is_empty(), "已经是最新版本时不应产生备份");
}

#[test]
fn newer_state_version_refuses_to_open() {
    let conn = db::open_memory().unwrap();
    conn.execute(
        "INSERT INTO state_version(version, applied_at, note) VALUES ('9.9.9-future','x','x')",
        [],
    )
    .unwrap();
    let err = db::migrate(&conn, None).unwrap_err();
    assert_eq!(err.code, "conflict");
    assert!(err.message.contains("9.9.9-future"));
}

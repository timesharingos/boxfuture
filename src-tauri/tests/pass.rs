use boxfuture_lib::db;
use boxfuture_lib::domain::*;
use boxfuture_lib::engine::pass::{pass_dates, PassInput};
use boxfuture_lib::engine::Book;

fn setup() -> rusqlite::Connection {
    let conn = db::open_memory().unwrap();
    db::setup_defaults(&conn).unwrap();
    conn
}

#[test]
fn pass_dates_daily_starts_from_start_date() {
    let dates = pass_dates("daily", "", "2026-12-20", "2026-12");
    assert_eq!(dates.first().unwrap(), "2026-12-20");
    assert_eq!(dates.last().unwrap(), "2026-12-31");
    assert_eq!(dates.len(), 12);
}

#[test]
fn pass_dates_weekly() {
    // 2026-12 的周一是 7/14/21/28
    let dates = pass_dates("weekly", "1", "2026-12-01", "2026-12");
    assert_eq!(
        dates,
        vec!["2026-12-07", "2026-12-14", "2026-12-21", "2026-12-28"]
    );
}

#[test]
fn pass_dates_interval_anchors_on_start_date() {
    let dates = pass_dates("interval", "3", "2026-12-02", "2026-12");
    assert_eq!(
        dates,
        vec![
            "2026-12-02",
            "2026-12-05",
            "2026-12-08",
            "2026-12-11",
            "2026-12-14",
            "2026-12-17",
            "2026-12-20",
            "2026-12-23",
            "2026-12-26",
            "2026-12-29"
        ]
    );
}

#[test]
fn pass_dates_monthly_clamps_short_month() {
    // 2 月没有 31 号 → 夹到月末；30 和 31 都夹到 28 时去重
    let dates = pass_dates("monthly", "31", "2026-01-01", "2026-02");
    assert_eq!(dates, vec!["2026-02-28"]);
    let dates = pass_dates("monthly", "30,31", "2026-01-01", "2026-02");
    assert_eq!(dates, vec!["2026-02-28"]);
}

#[test]
fn pass_dates_skip_days_before_start() {
    let dates = pass_dates("monthly", "5", "2026-12-22", "2026-12");
    assert!(dates.is_empty());
    let dates = pass_dates("monthly", "5", "2026-12-22", "2027-01");
    assert_eq!(dates, vec!["2027-01-05"]);
}

#[test]
fn daily_pass_generates_rest_of_month_and_locks_budget() {
    let conn = setup();
    let book = Book::new(&conn);
    let today = today();
    let month = current_month();
    let end = chrono::NaiveDate::parse_from_str(&month_end(&month), "%Y-%m-%d").unwrap();
    let start = chrono::NaiveDate::parse_from_str(&today, "%Y-%m-%d").unwrap();
    let days_left = (end - start).num_days() + 1;

    let p = book
        .tx(|| {
            book.create_pass(PassInput {
                name: "饭费".into(),
                account_id: "acc_daily".into(),
                pool: Pool::Recurring,
                amount: 1000,
                schedule: "daily".into(),
                schedule_arg: None,
                note: None,
            })
        })
        .unwrap();

    assert_eq!(p.occurrences_this_month, days_left);
    assert_eq!(p.total_this_month, 1000 * days_left);
    assert_eq!(
        book.recurring_balance("acc_daily", &month).unwrap(),
        500_000 - 1000 * days_left
    );
    let obs = book.list_obligations(false, None).unwrap();
    assert_eq!(obs.len() as i64, days_left);
    assert!(obs.iter().all(|o| o.kind == "accrual" && o.status == "pending"));

    // 幂等：再跑一次不会重复生成
    let n = book.ensure_passes().unwrap();
    assert_eq!(n, 0);
    assert_eq!(book.list_passes().unwrap()[0].occurrences_this_month, days_left);
}

#[test]
fn pausing_stops_generation_and_deleting_keeps_accruals() {
    let conn = setup();
    let book = Book::new(&conn);
    let month = current_month();

    let p = book
        .tx(|| {
            book.create_pass(PassInput {
                name: "饭费".into(),
                account_id: "acc_daily".into(),
                pool: Pool::Recurring,
                amount: 1000,
                schedule: "daily".into(),
                schedule_arg: None,
                note: None,
            })
        })
        .unwrap();
    let generated = p.occurrences_this_month;
    assert!(generated > 0);

    book.tx(|| book.set_pass_active(p.id, false)).unwrap();
    assert!(!book.list_passes().unwrap()[0].active);
    assert_eq!(book.ensure_passes().unwrap(), 0);

    book.tx(|| book.delete_pass(p.id)).unwrap();
    assert!(book.list_passes().unwrap().is_empty());
    // 已生成的计提保留，预算仍然锁定
    assert_eq!(
        book.list_obligations(false, None).unwrap().len() as i64,
        generated
    );
    assert_eq!(
        book.recurring_balance("acc_daily", &month).unwrap(),
        500_000 - 1000 * generated
    );
}

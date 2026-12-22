-- 通行证：一组按周期自动生成的计提（占位）
CREATE TABLE IF NOT EXISTS pass (
  id            INTEGER PRIMARY KEY AUTOINCREMENT,
  name          TEXT NOT NULL,
  account_id    TEXT NOT NULL,
  pool          TEXT NOT NULL,              -- recurring | oneoff
  amount        INTEGER NOT NULL,           -- 每次发生金额（分）
  schedule      TEXT NOT NULL,              -- daily | weekly | interval | monthly
  schedule_arg  TEXT NOT NULL DEFAULT '',   -- weekly: 1,3,5；interval: 3；monthly: 1,15
  start_date    TEXT NOT NULL,              -- 创建日（也是 >= 过滤线与每 N 天的锚点）
  active        INTEGER NOT NULL DEFAULT 1, -- 0 = 暂停
  deleted       INTEGER NOT NULL DEFAULT 0, -- 0 = 正常，1 = 已删除（模板）
  note          TEXT,
  created_at    TEXT NOT NULL,
  updated_at    TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS pass_occurrence (
  id              INTEGER PRIMARY KEY AUTOINCREMENT,
  pass_id         INTEGER NOT NULL,
  occurrence_date TEXT NOT NULL,
  event_id        TEXT NOT NULL,
  obligation_id   TEXT NOT NULL,
  created_at      TEXT NOT NULL,
  UNIQUE(pass_id, occurrence_date)
);

CREATE INDEX IF NOT EXISTS idx_pass_occ ON pass_occurrence(pass_id, occurrence_date);

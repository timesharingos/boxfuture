-- stateversion: 数据模型状态版本记录
-- 每次 stateversion 迁移会在这里插入一行；当前版本 = 最后一行。
CREATE TABLE IF NOT EXISTS state_version (
  id         INTEGER PRIMARY KEY AUTOINCREMENT,
  version    TEXT NOT NULL UNIQUE,
  applied_at TEXT NOT NULL,
  note       TEXT
);

-- 邮箱提醒与邮件同步：仅暂存，不写账本。
-- 账本仍由用户确认输入后通过 engine 写入。

CREATE TABLE IF NOT EXISTS mail_state (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  uidvalidity INTEGER,
  last_uid INTEGER NOT NULL DEFAULT 0,
  last_sync_at TEXT,
  last_sync_error TEXT,
  last_worker_at TEXT,
  last_worker_error TEXT
);
INSERT OR IGNORE INTO mail_state(id) VALUES (1);

-- 已处理的邮件（按 Message-ID 幂等；没有 Message-ID 时用 UID 键）
CREATE TABLE IF NOT EXISTS mail_message (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  message_key TEXT NOT NULL UNIQUE,
  uid INTEGER,
  uidvalidity INTEGER,
  subject TEXT NOT NULL DEFAULT '',
  from_addr TEXT,
  sent_at TEXT,
  status TEXT NOT NULL DEFAULT 'ok', -- ok | partial | error
  error TEXT,
  item_count INTEGER NOT NULL DEFAULT 0,
  fetched_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_mail_message_sent ON mail_message(sent_at);

-- 邮件解析出的待定记录；status=pending 时会被返回给前端并入 DWIM 缓冲
CREATE TABLE IF NOT EXISTS mail_item (
  id TEXT PRIMARY KEY,
  message_id INTEGER NOT NULL REFERENCES mail_message(id) ON DELETE CASCADE,
  item_index INTEGER NOT NULL,
  kind TEXT NOT NULL,
  tag TEXT NOT NULL,
  payload TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'pending', -- pending | imported
  created_at TEXT NOT NULL,
  imported_at TEXT,
  UNIQUE(message_id, item_index)
);
CREATE INDEX IF NOT EXISTS idx_mail_item_status ON mail_item(status);

-- 每日提醒占位/结果（每个日期最多一封）；sending/sent/failed 用于跨进程原子占位
CREATE TABLE IF NOT EXISTS mail_reminder (
  remind_date TEXT PRIMARY KEY,
  kind TEXT NOT NULL DEFAULT 'today', -- today | catchup
  status TEXT NOT NULL DEFAULT 'sending', -- sending | sent | failed
  attempts INTEGER NOT NULL DEFAULT 0,
  last_attempt_at TEXT,
  sent_at TEXT,
  message_id TEXT,
  error TEXT
);

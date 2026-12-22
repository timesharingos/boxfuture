-- 提醒占位增加 claim_token：sending 被陈旧接管后，旧进程不能再改写状态。
-- 用重建表的方式保持幂等（旧库可能已应用过 0004；合成/开发库也可能重跑迁移）。
DROP TABLE IF EXISTS mail_reminder_new;
CREATE TABLE mail_reminder_new (
  remind_date TEXT PRIMARY KEY,
  kind TEXT NOT NULL DEFAULT 'today',
  status TEXT NOT NULL DEFAULT 'sending',
  attempts INTEGER NOT NULL DEFAULT 0,
  last_attempt_at TEXT,
  sent_at TEXT,
  message_id TEXT,
  error TEXT,
  claim_token TEXT
);
INSERT OR REPLACE INTO mail_reminder_new(
  remind_date, kind, status, attempts, last_attempt_at, sent_at, message_id, error, claim_token
)
SELECT remind_date, kind, status, attempts, last_attempt_at, sent_at, message_id, error, NULL
FROM mail_reminder;
DROP TABLE mail_reminder;
ALTER TABLE mail_reminder_new RENAME TO mail_reminder;

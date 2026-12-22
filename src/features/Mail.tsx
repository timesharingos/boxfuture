import { t } from "../lib/i18n";
import { useEffect, useState } from "react";
import { useQueryClient } from "@tanstack/react-query";
import { useNavigate } from "react-router-dom";
import {
  MAIL_STATUS_KEY,
  useBootstrap,
  useInvalidateAll,
  useMailStatus,
} from "../lib/queries";
import { api, errorMessage } from "../lib/ipc";
import { formatMailTime, pullMailIntoDwim } from "../lib/mail";
import type { PullMailResult } from "../lib/mail";
import type { MailSettingsInput, MailStatusView } from "../lib/types";
import {
  Badge,
  Button,
  Card,
  Empty,
  Field,
  Input,
  SectionTitle,
  Segmented,
  Select,
  toast,
} from "../components/ui";

// ---------------------------------------------------------------------------
// 表单与预设
// ---------------------------------------------------------------------------

type Security = "ssl" | "starttls" | "none";
type PresetKey = "163" | "qq" | "gmail" | "custom";

interface MailFormState {
  address: string;
  login: string;
  password: string;
  smtpHost: string;
  smtpPort: string;
  smtpSecurity: Security;
  imapHost: string;
  imapPort: string;
  imapSecurity: Security;
  allowedSenders: string;
  token: string;
  reminderEnabled: boolean;
  reminderTime: string;
  reminderAccount: string;
  reminderPool: "recurring" | "oneoff";
  reminderTag: string;
  reminderCatchup: boolean;
}

interface ProviderPreset {
  key: Exclude<PresetKey, "custom">;
  label: string;
  domains: string[];
  smtpHost: string;
  smtpPort: number;
  smtpSecurity: Security;
  imapHost: string;
  imapPort: number;
  imapSecurity: Security;
}

const PRESETS: ProviderPreset[] = [
  {
    key: "163",
    label: "163 邮箱",
    domains: ["163.com"],
    smtpHost: "smtp.163.com",
    smtpPort: 465,
    smtpSecurity: "ssl",
    imapHost: "imap.163.com",
    imapPort: 993,
    imapSecurity: "ssl",
  },
  {
    key: "qq",
    label: "QQ 邮箱",
    domains: ["qq.com", "foxmail.com", "vip.qq.com"],
    smtpHost: "smtp.qq.com",
    smtpPort: 465,
    smtpSecurity: "ssl",
    imapHost: "imap.qq.com",
    imapPort: 993,
    imapSecurity: "ssl",
  },
  {
    key: "gmail",
    label: "Gmail",
    domains: ["gmail.com", "googlemail.com"],
    smtpHost: "smtp.gmail.com",
    smtpPort: 465,
    smtpSecurity: "ssl",
    imapHost: "imap.gmail.com",
    imapPort: 993,
    imapSecurity: "ssl",
  },
];

const SECURITY_OPTIONS: { value: Security; label: string }[] = [
  { value: "ssl", label: "SSL/TLS" },
  { value: "starttls", label: "STARTTLS" },
  { value: "none", label: "不加密" },
];

function asSecurity(v: string): Security {
  return v === "ssl" || v === "starttls" || v === "none" ? v : "ssl";
}

function asPool(v: string): "recurring" | "oneoff" {
  return v === "oneoff" ? "oneoff" : "recurring";
}

function formFromStatus(s: MailStatusView): MailFormState {
  return {
    address: s.address ?? "",
    login: s.login ?? "",
    password: "",
    smtpHost: s.smtpHost ?? "",
    smtpPort: s.smtpPort ? String(s.smtpPort) : "465",
    smtpSecurity: asSecurity(s.smtpSecurity),
    imapHost: s.imapHost ?? "",
    imapPort: s.imapPort ? String(s.imapPort) : "993",
    imapSecurity: asSecurity(s.imapSecurity),
    allowedSenders: s.allowedSenders ?? "",
    token: s.token ?? "",
    reminderEnabled: !!s.reminderEnabled,
    reminderTime: s.reminderTime || "21:00",
    reminderAccount: s.reminderAccount ?? "",
    reminderPool: asPool(s.reminderPool),
    reminderTag: s.reminderTag || "未分类",
    reminderCatchup: !!s.reminderCatchup,
  };
}

function presetKeyForHosts(smtpHost: string, imapHost: string): PresetKey {
  const sh = (smtpHost ?? "").trim().toLowerCase();
  const ih = (imapHost ?? "").trim().toLowerCase();
  const hit = PRESETS.find((p) => p.smtpHost === sh && p.imapHost === ih);
  return hit ? hit.key : "custom";
}

function detectPresetByAddress(address: string): ProviderPreset | undefined {
  const m = address.trim().toLowerCase().match(/@([^@\s]+)$/);
  if (!m) return undefined;
  const domain = m[1].replace(/\.+$/, "");
  return PRESETS.find((p) => p.domains.includes(domain));
}

function parsePort(text: string): number | null {
  const s = text.trim();
  if (!/^\d+$/.test(s)) return null;
  const n = Number(s);
  if (!Number.isInteger(n) || n < 1 || n > 65535) return null;
  return n;
}

// ---------------------------------------------------------------------------
// 展示用标签（未知值原样兜底）
// ---------------------------------------------------------------------------

function reminderKindLabel(kind: string): string {
  switch (kind) {
    case "today":
      return t("今天");
    case "catchup":
      return t("补发");
    default:
      return kind;
  }
}

function reminderStatusLabel(status: string): string {
  switch (status) {
    case "sending":
      return t("发送中");
    case "sent":
      return t("已发送");
    case "failed":
      return t("失败");
    default:
      return status;
  }
}

function reminderStatusTone(status: string): "emerald" | "rose" | "sky" | "slate" {
  switch (status) {
    case "sent":
      return "emerald";
    case "failed":
      return "rose";
    case "sending":
      return "sky";
    default:
      return "slate";
  }
}

function messageStatusLabel(status: string): string {
  switch (status) {
    case "ok":
      return t("成功");
    case "partial":
      return t("部分失败");
    case "error":
      return t("失败");
    default:
      return status;
  }
}

function messageStatusTone(status: string): "emerald" | "amber" | "rose" | "slate" {
  switch (status) {
    case "ok":
      return "emerald";
    case "partial":
      return "amber";
    case "error":
      return "rose";
    default:
      return "slate";
  }
}

// ---------------------------------------------------------------------------
// 代码示例块（可复制；clipboard 不可用时回退到 execCommand）
// ---------------------------------------------------------------------------

function CodeBlock({ code }: { code: string }) {
  const [copied, setCopied] = useState(false);

  async function copy() {
    try {
      if (!navigator.clipboard?.writeText) throw new Error("clipboard unavailable");
      await navigator.clipboard.writeText(code);
    } catch {
      try {
        const ta = document.createElement("textarea");
        ta.value = code;
        ta.style.position = "fixed";
        ta.style.top = "0";
        ta.style.left = "0";
        ta.style.opacity = "0";
        document.body.appendChild(ta);
        ta.focus();
        ta.select();
        const ok = document.execCommand("copy");
        document.body.removeChild(ta);
        if (!ok) throw new Error("copy failed");
      } catch {
        toast(t("复制失败，请手动选择文本复制"), "error");
        return;
      }
    }
    setCopied(true);
    window.setTimeout(() => setCopied(false), 1500);
    toast(t("已复制"), "success");
  }

  return (
    <div className="relative">
      <pre className="overflow-x-auto rounded-md border border-slate-800 bg-slate-950/70 py-2 pl-2.5 pr-14 font-mono text-[11px] leading-relaxed text-slate-300">
        {code}
      </pre>
      <button
        type="button"
        className="btn btn-ghost btn-sm absolute right-1 top-1"
        onClick={copy}
      >
        {copied ? t("已复制") : t("复制")}
      </button>
    </div>
  );
}

const SUBJECT_EXAMPLE =
  "[BF1] spot | date=2026-12-22 | account=日常卡 | pool=recurring | tag=餐饮";
const SUBJECT_TOKEN_EXAMPLE =
  "[BF1:my-token] spot | date=2026-12-22 | account=日常卡 | pool=recurring | tag=餐饮";
const SUBJECT_AMOUNT_EXAMPLE =
  "[BF1] spot | date=2026-12-22 | account=日常卡 | amount=35 | title=午饭";
const BODY_EXAMPLE = "35 午饭\n18 咖啡 | 便利店";
const CSV_EXAMPLE = "amount,title,note\n35,午饭,\n18,咖啡,便利店";
const JSON_EXAMPLE = '{ "items": [{"amount": 35, "title": "午饭"}] }';

// ---------------------------------------------------------------------------
// 邮件页
// ---------------------------------------------------------------------------

export default function MailPage() {
  const mail = useMailStatus();
  const boot = useBootstrap();
  const qc = useQueryClient();
  const invalidate = useInvalidateAll();
  const navigate = useNavigate();

  // 表单只在首次拿到状态时初始化；之后由保存返回值更新，避免后台 refetch 覆盖用户输入
  const [form, setForm] = useState<MailFormState | null>(null);
  const [preset, setPreset] = useState<PresetKey>("custom");
  const [saving, setSaving] = useState(false);
  const [testing, setTesting] = useState(false);
  const [bgBusy, setBgBusy] = useState(false);
  const [syncing, setSyncing] = useState(false);
  const [syncResult, setSyncResult] = useState<PullMailResult | null>(null);

  useEffect(() => {
    if (!mail.data || form !== null) return;
    setForm(formFromStatus(mail.data));
    setPreset(presetKeyForHosts(mail.data.smtpHost, mail.data.imapHost));
  }, [mail.data, form]);

  if (!mail.data) {
    if (mail.isError) {
      return <Empty title={t("读取邮件设置失败")} hint={errorMessage(mail.error)} />;
    }
    return <Empty title={t("加载中…")} />;
  }
  const status = mail.data;
  if (!form) return <Empty title={t("加载中…")} />;

  const accounts = boot.data?.accounts ?? [];
  const activeAccounts = accounts.filter((a) => !a.archived);
  const reminderList = [...(status.reminders ?? [])]
    .sort((a, b) => (a.date < b.date ? 1 : a.date > b.date ? -1 : 0))
    .slice(0, 8);
  const messageList = [...(status.messages ?? [])]
    .sort((a, b) => {
      // 后端按 fetched_at DESC 返回最近 20 条；这里保持“最近处理”的顺序，只截取最近 8 条
      const ka = a.fetchedAt || "";
      const kb = b.fetchedAt || "";
      if (ka !== kb) return ka < kb ? 1 : -1;
      return b.id - a.id;
    })
    .slice(0, 8);
  const syncFailed = (syncResult?.sync.messages ?? []).filter((m) => !!m.error);

  function update<K extends keyof MailFormState>(key: K, value: MailFormState[K]) {
    setForm((prev) => (prev ? { ...prev, [key]: value } : prev));
  }

  function applyPreset(key: PresetKey) {
    setPreset(key);
    if (key === "custom") return;
    const p = PRESETS.find((x) => x.key === key);
    if (!p) return;
    setForm((prev) =>
      prev
        ? {
            ...prev,
            smtpHost: p.smtpHost,
            smtpPort: String(p.smtpPort),
            smtpSecurity: p.smtpSecurity,
            imapHost: p.imapHost,
            imapPort: String(p.imapPort),
            imapSecurity: p.imapSecurity,
          }
        : prev,
    );
  }

  /** 输入邮箱地址时按域名识别服务商，仅补空字段，不覆盖已填写的服务器/端口。 */
  function handleAddressChange(value: string) {
    if (!form) return;
    const hit = detectPresetByAddress(value);
    const next: MailFormState = { ...form, address: value };
    if (hit) {
      let filled = false;
      if (!next.smtpHost.trim()) {
        next.smtpHost = hit.smtpHost;
        filled = true;
      }
      if (!next.smtpPort.trim()) {
        next.smtpPort = String(hit.smtpPort);
        filled = true;
      }
      if (!next.imapHost.trim()) {
        next.imapHost = hit.imapHost;
        filled = true;
      }
      if (!next.imapPort.trim()) {
        next.imapPort = String(hit.imapPort);
        filled = true;
      }
      if (filled) setPreset(hit.key);
    }
    setForm(next);
  }

  async function saveSettings() {
    if (saving || !form) return;
    const address = form.address.trim();
    if (!address) return toast(t("请填写邮箱地址"), "error");
    if (!/^[^\s@]+@[^\s@]+\.[^\s@]+$/.test(address)) {
      return toast(t("邮箱地址格式不正确"), "error");
    }
    const smtpHost = form.smtpHost.trim();
    const imapHost = form.imapHost.trim();
    if (!smtpHost) return toast(t("请填写 SMTP 服务器"), "error");
    if (!imapHost) return toast(t("请填写 IMAP 服务器"), "error");
    const smtpPort = parsePort(form.smtpPort);
    if (smtpPort === null) return toast(t("SMTP 端口必须是 1–65535 的整数"), "error");
    const imapPort = parsePort(form.imapPort);
    if (imapPort === null) return toast(t("IMAP 端口必须是 1–65535 的整数"), "error");
    const token = form.token.trim();
    if (token && (token.length > 64 || !/^[A-Za-z0-9_-]+$/.test(token))) {
      return toast(t("验证 token 只能包含字母、数字、_ 和 -，最多 64 个字符"), "error");
    }
    if (!form.password && !status.passwordSet) {
      return toast(t("请填写邮箱密码/授权码"), "error");
    }
    const reminderTime = form.reminderTime.trim() || "21:00";
    if (!/^([01]\d|2[0-3]):[0-5]\d$/.test(reminderTime)) {
      return toast(t("提醒时间格式应为 HH:MM"), "error");
    }
    const input: MailSettingsInput = {
      address,
      login: form.login.trim() || address,
      // 留空传 ""，后端保留已保存的密码/授权码
      password: form.password || "",
      smtpHost,
      smtpPort,
      smtpSecurity: form.smtpSecurity,
      imapHost,
      imapPort,
      imapSecurity: form.imapSecurity,
      allowedSenders: form.allowedSenders.trim(),
      token,
      reminderEnabled: form.reminderEnabled,
      reminderTime,
      reminderAccount: form.reminderAccount,
      reminderPool: form.reminderPool,
      reminderTag: form.reminderTag.trim() || "未分类",
      reminderCatchup: form.reminderCatchup,
    };
    setSaving(true);
    try {
      const saved = await api.saveMailSettings(input);
      qc.setQueryData(MAIL_STATUS_KEY, saved);
      setForm(formFromStatus(saved));
      setPreset(presetKeyForHosts(saved.smtpHost, saved.imapHost));
      toast(t("邮件设置已保存"), "success");
    } catch (e) {
      toast(errorMessage(e), "error");
    } finally {
      setSaving(false);
    }
  }

  async function sendTest() {
    if (testing) return;
    if (!status.configured) {
      return toast(t("请先保存邮箱设置，再发送测试邮件"), "error");
    }
    setTesting(true);
    try {
      await api.sendTestMail();
      toast(t("测试邮件已发送到你的邮箱，可直接回复它记账"), "success");
    } catch (e) {
      toast(errorMessage(e), "error");
    } finally {
      setTesting(false);
    }
  }

  async function toggleBackground() {
    if (bgBusy) return;
    const next = !status.backgroundInstalled;
    setBgBusy(true);
    try {
      const res = await api.setMailBackground(next);
      qc.setQueryData<MailStatusView>(MAIL_STATUS_KEY, (prev) =>
        prev ? { ...prev, backgroundInstalled: res.installed } : prev,
      );
      invalidate();
      toast(res.installed ? t("已启用后台提醒") : t("已关闭后台提醒"), "success");
    } catch (e) {
      // 例如 UAC 取消 / 权限不足：后端返回中文错误，原样展示
      toast(errorMessage(e), "error");
    } finally {
      setBgBusy(false);
    }
  }

  async function syncNow() {
    if (syncing) return;
    setSyncing(true);
    setSyncResult(null);
    try {
      const res = await pullMailIntoDwim();
      setSyncResult(res);
      const failed = (res.sync.messages ?? []).filter((m) => !!m.error);
      if (res.sync.error) toast(res.sync.error, "error");
      if (res.added > 0) {
        toast(t("已从邮件拉入 {{n}} 笔记录（尚未写入账本）", { n: res.added }), "success");
      } else if (!res.sync.error && failed.length === 0) {
        toast(t("没有新的邮件记录"), "info");
      }
      if (res.ackError) {
        toast(
          t("记录已拉入缓冲，但标记邮件已导入失败：{{e}}", { e: res.ackError }),
          "error",
        );
      }
      qc.invalidateQueries({ queryKey: MAIL_STATUS_KEY });
    } catch (e) {
      toast(errorMessage(e), "error");
    } finally {
      setSyncing(false);
    }
  }

  return (
    <div className="space-y-4">
      <div>
        <h1 className="text-[15px] font-semibold text-slate-100">{t("邮件提醒与同步")}</h1>
        <div className="mt-1 text-[12px] leading-relaxed text-slate-400">
          {t("通过邮件回复记账、每天定时提醒记账；解析出的记录只会先进入「聚合录入」的本地缓冲，确认入库后才会写入账本，不会自动记账。")}
        </div>
      </div>

      <div className="grid grid-cols-1 gap-4 lg:grid-cols-2">
        {/* ------------------------------ 左列 ------------------------------ */}
        <div className="space-y-4">
          <div>
            <SectionTitle>{t("邮箱连接")}</SectionTitle>
            <Card className="card-pad space-y-3">
              <Field
                label={t("邮箱地址")}
                required
                hint={t("用于发件与接收回复，也是默认的登录用户名")}
              >
                <Input
                  type="email"
                  value={form.address}
                  onChange={(e) => handleAddressChange(e.target.value)}
                  placeholder="you@example.com"
                  autoComplete="off"
                  spellCheck={false}
                />
              </Field>

              <div className="grid grid-cols-1 gap-2 sm:grid-cols-2">
                <Field label={t("登录用户名")} hint={t("留空则使用邮箱地址")}>
                  <Input
                    value={form.login}
                    onChange={(e) => update("login", e.target.value)}
                    placeholder={form.address || t("默认同邮箱地址")}
                    autoComplete="off"
                    spellCheck={false}
                  />
                </Field>
                <Field
                  label={t("密码 / 授权码")}
                  hint={status.passwordSet ? t("已保存；留空表示不修改") : t("尚未保存密码")}
                >
                  <Input
                    type="password"
                    value={form.password}
                    onChange={(e) => update("password", e.target.value)}
                    placeholder={
                      status.passwordSet ? t("已保存，留空不修改") : t("请输入授权码")
                    }
                    autoComplete="new-password"
                  />
                </Field>
              </div>

              <div className="rounded-md border border-amber-800/40 bg-amber-950/20 px-2.5 py-1.5 text-[11px] leading-relaxed text-amber-200/90">
                {t("请使用邮箱设置里的「客户端授权码 / 应用专用密码」（QQ、163、Gmail 等），不要填写网页登录密码。")}
              </div>

              <Field
                label={t("服务商预设")}
                hint={t("选择后自动填入 SMTP / IMAP 配置；输入邮箱地址也会尝试自动识别（仅补充空字段，不覆盖已填写的内容）")}
              >
                <Select
                  value={preset}
                  onChange={(e) => applyPreset(e.target.value as PresetKey)}
                >
                  {PRESETS.map((p) => (
                    <option key={p.key} value={p.key}>
                      {t(p.label)}
                    </option>
                  ))}
                  <option value="custom">{t("自定义")}</option>
                </Select>
              </Field>

              <div className="grid grid-cols-[minmax(0,1fr)_88px_116px] gap-2">
                <Field label={t("SMTP 服务器")} required>
                  <Input
                    value={form.smtpHost}
                    onChange={(e) => update("smtpHost", e.target.value)}
                    placeholder="smtp.example.com"
                    autoComplete="off"
                    spellCheck={false}
                  />
                </Field>
                <Field label={t("端口")} required>
                  <Input
                    type="number"
                    inputMode="numeric"
                    min={1}
                    max={65535}
                    className="num"
                    value={form.smtpPort}
                    onChange={(e) => update("smtpPort", e.target.value)}
                  />
                </Field>
                <Field label={t("安全方式")}>
                  <Select
                    value={form.smtpSecurity}
                    onChange={(e) => update("smtpSecurity", asSecurity(e.target.value))}
                  >
                    {SECURITY_OPTIONS.map((o) => (
                      <option key={o.value} value={o.value}>
                        {t(o.label)}
                      </option>
                    ))}
                  </Select>
                </Field>
              </div>

              <div className="grid grid-cols-[minmax(0,1fr)_88px_116px] gap-2">
                <Field label={t("IMAP 服务器")} required>
                  <Input
                    value={form.imapHost}
                    onChange={(e) => update("imapHost", e.target.value)}
                    placeholder="imap.example.com"
                    autoComplete="off"
                    spellCheck={false}
                  />
                </Field>
                <Field label={t("端口")} required>
                  <Input
                    type="number"
                    inputMode="numeric"
                    min={1}
                    max={65535}
                    className="num"
                    value={form.imapPort}
                    onChange={(e) => update("imapPort", e.target.value)}
                  />
                </Field>
                <Field label={t("安全方式")}>
                  <Select
                    value={form.imapSecurity}
                    onChange={(e) => update("imapSecurity", asSecurity(e.target.value))}
                  >
                    {SECURITY_OPTIONS.map((o) => (
                      <option key={o.value} value={o.value}>
                        {t(o.label)}
                      </option>
                    ))}
                  </Select>
                </Field>
              </div>

              <Field
                label={t("允许的发件人")}
                hint={t("多个地址用逗号分隔；留空则只接受邮箱自身地址。只有白名单发件人的邮件会被处理。")}
              >
                <Input
                  value={form.allowedSenders}
                  onChange={(e) => update("allowedSenders", e.target.value)}
                  placeholder={t("如：me@example.com, other@example.com")}
                  autoComplete="off"
                  spellCheck={false}
                />
              </Field>

              <Field
                label={t("主题验证 token（可选）")}
                hint={t("只允许字母、数字、_ 和 -（最多 64 个字符，区分大小写）；设置后主题前缀必须为 [BF1:token]，提醒邮件会自动带上；留空则主题以 [BF1] 开头即可（不校验 token）。")}
              >
                <Input
                  value={form.token}
                  onChange={(e) => update("token", e.target.value)}
                  placeholder="my-token"
                  maxLength={64}
                  autoComplete="off"
                  spellCheck={false}
                />
              </Field>

              <div className="flex flex-wrap items-center gap-2 pt-1">
                <Button variant="primary" onClick={saveSettings} disabled={saving}>
                  {saving ? t("保存中…") : t("保存设置")}
                </Button>
                <Button onClick={sendTest} disabled={testing || saving}>
                  {testing ? t("发送中…") : t("发送测试邮件")}
                </Button>
                <span className="text-[11px] text-slate-500">
                  {t("测试邮件使用已保存的设置；直接回复它即可记账。")}
                </span>
              </div>
            </Card>
          </div>

          <div>
            <SectionTitle>{t("提醒设置")}</SectionTitle>
            <Card className="card-pad space-y-3">
              <label className="flex cursor-pointer items-center gap-2 text-[12px] text-slate-200">
                <input
                  type="checkbox"
                  className="h-4 w-4 shrink-0 accent-sky-500"
                  checked={form.reminderEnabled}
                  onChange={(e) => update("reminderEnabled", e.target.checked)}
                />
                <span>{t("启用每日邮件提醒")}</span>
              </label>

              <div className="grid grid-cols-2 gap-2">
                <Field label={t("提醒时间")} hint={t("默认 21:00；每天最多一封")}>
                  <Input
                    type="time"
                    className="num"
                    value={form.reminderTime}
                    onChange={(e) => update("reminderTime", e.target.value)}
                  />
                </Field>
                <Field label={t("默认账户")} hint={t("留空 = 第一个可用账户")}>
                  <Select
                    value={form.reminderAccount}
                    onChange={(e) => update("reminderAccount", e.target.value)}
                  >
                    <option value="">{t("第一个可用账户（默认）")}</option>
                    {activeAccounts.map((a) => (
                      <option key={a.id} value={a.id}>
                        {a.name}
                      </option>
                    ))}
                    {form.reminderAccount &&
                      !activeAccounts.some((a) => a.id === form.reminderAccount) && (
                        <option value={form.reminderAccount}>
                          {form.reminderAccount} ({t("已归档")})
                        </option>
                      )}
                  </Select>
                </Field>
              </div>

              <div className="grid grid-cols-2 gap-2">
                <Field label={t("默认预算池")}>
                  <Segmented
                    value={form.reminderPool}
                    onChange={(v) => update("reminderPool", v)}
                    options={[
                      { value: "recurring", label: t("规律") },
                      { value: "oneoff", label: t("一次性") },
                    ]}
                  />
                </Field>
                <Field label={t("默认临时 tag")} hint={t("提醒邮件与未写 tag 的邮件记录使用")}>
                  <Input
                    value={form.reminderTag}
                    onChange={(e) => update("reminderTag", e.target.value)}
                    placeholder={t("未分类")}
                    maxLength={120}
                  />
                </Field>
              </div>

              <div>
                <label className="flex cursor-pointer items-center gap-2 text-[12px] text-slate-200">
                  <input
                    type="checkbox"
                    className="h-4 w-4 shrink-0 accent-sky-500"
                    checked={form.reminderCatchup}
                    onChange={(e) => update("reminderCatchup", e.target.checked)}
                  />
                  <span>{t("补发昨天错过的提醒")}</span>
                </label>
                <div className="mt-1 pl-6 text-[11px] leading-relaxed text-slate-500">
                  {t("应用或后台未在提醒时间运行时，下次启动会补发昨天；不补发更早的，启用当天也不补发昨天。")}
                </div>
              </div>

              <div className="space-y-1 rounded-md border border-slate-800/70 bg-slate-950/30 px-2.5 py-2 text-[11px] leading-relaxed text-slate-500">
                <div>
                  · {t("只统计真实录入（手动记账或邮件审批入账）；通行证自动计提与月结不算记录。")}
                </div>
                <div>· {t("已结账月份不提醒；每天最多一封提醒。")}</div>
                <div>
                  · {t("启用后，如果今天已过提醒时间且今天还没有记录，可能会立即发送今天的提醒。")}
                </div>
                <div>· {t("提醒邮件的主题本身就是可回复的记账模板，直接回复即可。")}</div>
              </div>

              <div className="flex flex-wrap items-center gap-2">
                <Button variant="primary" onClick={saveSettings} disabled={saving}>
                  {saving ? t("保存中…") : t("保存设置")}
                </Button>
                <span className="text-[11px] text-slate-500">
                  {t("修改提醒设置后需点「保存设置」生效（与邮箱连接一起保存）。")}
                </span>
              </div>

              {boot.data && activeAccounts.length === 0 && (
                <div className="rounded-md border border-amber-800/40 bg-amber-950/20 px-2.5 py-1.5 text-[11px] leading-relaxed text-amber-200/90">
                  {t("还没有可用账户：启用提醒前请先到「账户」页创建账户。")}
                </div>
              )}

              <div className="space-y-2 border-t border-slate-800 pt-3">
                <div className="flex items-center justify-between gap-2">
                  <div className="text-[12px] font-medium text-slate-200">
                    {t("后台提醒")}
                  </div>
                  <Badge tone={status.backgroundInstalled ? "emerald" : "slate"}>
                    {status.backgroundInstalled ? t("已启用") : t("未启用")}
                  </Badge>
                </div>

                <div className="grid grid-cols-[96px_minmax(0,1fr)] gap-x-2 gap-y-1 text-[11px]">
                  <div className="text-slate-500">{t("最近后台检查")}</div>
                  <div>
                    <div className="num text-slate-300">
                      {formatMailTime(status.lastWorkerAt)}
                    </div>
                    {status.lastWorkerError && (
                      <div className="mt-0.5 whitespace-pre-wrap break-words text-rose-300">
                        {status.lastWorkerError}
                      </div>
                    )}
                  </div>
                  <div className="text-slate-500">{t("提醒起始日")}</div>
                  <div>
                    <div className="num text-slate-300">{status.reminderSince || "—"}</div>
                    <div className="mt-0.5 text-[10px] leading-relaxed text-slate-600">
                      {t("启用每日提醒的日期；早于该日不提醒、不补发")}
                    </div>
                  </div>
                </div>

                <div className="flex flex-wrap items-center gap-2">
                  <Button
                    variant={status.backgroundInstalled ? "warn" : "primary"}
                    onClick={toggleBackground}
                    disabled={bgBusy}
                  >
                    {bgBusy
                      ? t("处理中…")
                      : status.backgroundInstalled
                        ? t("关闭后台提醒")
                        : t("启用后台提醒")}
                  </Button>
                  <span className="text-[11px] text-slate-500">
                    {t("后台开关立即生效，无需点「保存设置」。")}
                  </span>
                </div>

                <div className="space-y-1 text-[11px] leading-relaxed text-slate-500">
                  <div>
                    · {t("会注册 Windows 计划任务 boxfuture-mail，每 5 分钟检查一次；关闭应用后仍可发送提醒。")}
                  </div>
                  <div>
                    · {t("首次启用或权限不足时可能弹出管理员 (UAC) 确认；取消则保持原状态。")}
                  </div>
                  <div>
                    · {t("是否发送提醒由「启用每日邮件提醒」控制；未启用后台提醒时，只有应用运行时才会检查提醒。")}
                  </div>
                  <div>
                    · {t("任务会指向当前程序与数据目录，移动程序后需重新开启或更新。")}
                  </div>
                  {!status.configured && (
                    <div className="text-amber-300/90">
                      · {t("请先保存邮箱设置，后台任务才能实际发送提醒。")}
                    </div>
                  )}
                </div>
              </div>
            </Card>
          </div>
        </div>

        {/* ------------------------------ 右列 ------------------------------ */}
        <div className="space-y-4">
          <div>
            <SectionTitle>{t("同步与状态")}</SectionTitle>
            <Card className="card-pad space-y-3">
              <div className="flex flex-wrap items-center gap-2">
                <Badge tone={status.configured ? "emerald" : "slate"}>
                  {status.configured ? t("已配置") : t("未配置")}
                </Badge>
                <Badge tone={status.backgroundInstalled ? "sky" : "slate"}>
                  {status.backgroundInstalled ? t("后台提醒已启用") : t("后台提醒未启用")}
                </Badge>
                <Badge tone={status.pendingCount > 0 ? "amber" : "slate"}>
                  {t("待拉入 {{n}} 笔", { n: status.pendingCount })}
                </Badge>
              </div>

              {!status.configured && (
                <div className="rounded-md border border-slate-800/70 bg-slate-950/30 px-2.5 py-1.5 text-[11px] leading-relaxed text-slate-500">
                  {t("尚未保存邮箱设置：先保存左侧连接信息，保存后即可同步邮件与接收提醒。")}
                </div>
              )}

              <div className="grid grid-cols-[96px_minmax(0,1fr)] gap-x-2 gap-y-1.5 text-[11px]">
                <div className="text-slate-500">{t("上次同步")}</div>
                <div>
                  <div className="num text-slate-300">
                    {formatMailTime(status.lastSyncAt)}
                  </div>
                  {status.lastSyncError && (
                    <div className="mt-0.5 whitespace-pre-wrap break-words text-rose-300">
                      {status.lastSyncError}
                    </div>
                  )}
                </div>
                <div className="text-slate-500">{t("上次后台检查")}</div>
                <div>
                  <div className="num text-slate-300">
                    {formatMailTime(status.lastWorkerAt)}
                  </div>
                  {status.lastWorkerError && (
                    <div className="mt-0.5 whitespace-pre-wrap break-words text-rose-300">
                      {status.lastWorkerError}
                    </div>
                  )}
                </div>
              </div>

              <div className="flex flex-wrap items-center gap-2">
                <Button
                  variant="primary"
                  onClick={syncNow}
                  disabled={syncing || saving || !status.configured}
                >
                  {syncing ? t("同步中…") : t("同步邮件并拉入 DWIM")}
                </Button>
                <Button onClick={() => navigate("/dwim")}>{t("去聚合录入")}</Button>
              </div>
              {!status.configured && (
                <div className="text-[11px] text-slate-500">{t("保存邮箱设置后即可同步。")}</div>
              )}
              <div className="text-[11px] leading-relaxed text-slate-500">
                {t("同步只把邮件里的待定记录加入「聚合录入」的本地缓冲，不会写账本；还要在聚合录入里点「确认入库」才会写入。")}
              </div>
              <div className="text-[11px] leading-relaxed text-slate-500">
                {t("首次同步只扫描最近 7 天的 INBOX，之后按 UID 增量；已读邮件也会处理，只读不会标已读或删除。")}
              </div>

              {syncResult && (
                <div className="space-y-2 rounded-md border border-slate-800 bg-slate-950/40 p-2.5">
                  <div className="flex flex-wrap items-center gap-x-3 gap-y-1 text-[11px]">
                    <span className="text-slate-400">
                      {t("扫描 {{s}} 封 · 匹配 {{m}} 封", {
                        s: syncResult.sync.scanned,
                        m: syncResult.sync.matched,
                      })}
                    </span>
                    <span
                      className={
                        syncResult.added > 0 ? "text-emerald-300" : "text-slate-400"
                      }
                    >
                      {t("新增 {{n}} 笔待定记录", { n: syncResult.added })}
                    </span>
                    <span className="text-slate-500">
                      {t("缓冲现有 {{n}} 笔", { n: syncResult.bufferCount })}
                    </span>
                  </div>
                  {syncResult.sync.error && (
                    <div className="whitespace-pre-wrap break-words text-[11px] text-rose-300">
                      {syncResult.sync.error}
                    </div>
                  )}
                  {syncResult.ackError && (
                    <div className="whitespace-pre-wrap break-words text-[11px] text-amber-300">
                      {t("记录已拉入缓冲，但标记邮件已导入失败：{{e}}", {
                        e: syncResult.ackError,
                      })}
                    </div>
                  )}
                  {syncFailed.length > 0 && (
                    <div className="space-y-1">
                      <div className="text-[11px] text-amber-300">
                        {t("以下邮件处理失败或部分失败：")}
                      </div>
                      <div className="max-h-[240px] space-y-1 overflow-auto pr-1">
                        {syncFailed.map((m, i) => (
                          <div
                            key={`${m.sentAt ?? ""}-${m.subject}-${i}`}
                            className="rounded border border-slate-800/70 px-2 py-1.5 text-[11px]"
                          >
                            <div className="flex flex-wrap items-center gap-2">
                              <Badge tone={m.status === "partial" ? "amber" : "rose"}>
                                {m.status === "partial" ? t("部分失败") : t("失败")}
                              </Badge>
                              <span className="num text-slate-500">
                                {formatMailTime(m.sentAt)}
                              </span>
                              <span className="min-w-0 flex-1 break-words text-slate-300">
                                {m.subject || t("（无主题）")}
                              </span>
                            </div>
                            <div className="mt-1 whitespace-pre-wrap break-words font-mono text-[10px] leading-relaxed text-rose-300">
                              {m.error}
                            </div>
                          </div>
                        ))}
                      </div>
                    </div>
                  )}
                  {syncResult.added > 0 && (
                    <div className="text-[11px] text-slate-500">
                      {t("新增记录已进入聚合录入缓冲；请点「去聚合录入」检查并确认入库。")}
                    </div>
                  )}
                </div>
              )}
            </Card>
          </div>

          <div>
            <SectionTitle>{t("最近提醒")}</SectionTitle>
            <Card className="card-pad">
              {reminderList.length === 0 ? (
                <Empty
                  title={t("暂无提醒记录")}
                  hint={t("启用每日提醒后，到点发送的提醒会显示在这里")}
                />
              ) : (
                <div className="space-y-1.5">
                  {reminderList.map((r) => (
                    <div
                      key={r.date}
                      className="rounded border border-slate-800/70 px-2 py-1.5 text-[11px]"
                    >
                      <div className="flex flex-wrap items-center gap-2">
                        <span className="num text-slate-300">{r.date}</span>
                        <Badge tone={r.kind === "catchup" ? "amber" : "slate"}>
                          {reminderKindLabel(r.kind)}
                        </Badge>
                        <Badge tone={reminderStatusTone(r.status)}>
                          {reminderStatusLabel(r.status)}
                        </Badge>
                        <span className="num ml-auto text-slate-500">
                          {formatMailTime(r.sentAt ?? r.lastAttemptAt)}
                        </span>
                      </div>
                      {r.attempts > 1 && (
                        <div className="mt-0.5 text-[10px] text-slate-600">
                          {t("已尝试 {{n}} 次", { n: r.attempts })}
                        </div>
                      )}
                      {r.error && (
                        <div className="mt-1 whitespace-pre-wrap break-words font-mono text-[10px] leading-relaxed text-rose-300">
                          {r.error}
                        </div>
                      )}
                    </div>
                  ))}
                </div>
              )}
            </Card>
          </div>

          <div>
            <SectionTitle>{t("最近邮件")}</SectionTitle>
            <Card className="card-pad">
              {messageList.length === 0 ? (
                <Empty
                  title={t("暂无邮件记录")}
                  hint={t("同步或回复提醒邮件后会显示在这里")}
                />
              ) : (
                <div className="space-y-1.5">
                  {messageList.map((m) => (
                    <div
                      key={m.id}
                      className="rounded border border-slate-800/70 px-2 py-1.5 text-[11px]"
                    >
                      <div className="flex flex-wrap items-center gap-2">
                        <Badge tone={messageStatusTone(m.status)}>
                          {messageStatusLabel(m.status)}
                        </Badge>
                        <span className="min-w-0 flex-1 break-words text-slate-300">
                          {m.subject || t("（无主题）")}
                        </span>
                        <span className="num shrink-0 text-slate-500">
                          {formatMailTime(m.sentAt ?? m.fetchedAt)}
                        </span>
                      </div>
                      <div className="mt-0.5 flex flex-wrap items-center gap-x-2 gap-y-0.5 text-[10px] text-slate-600">
                        <span>{t("{{n}} 条记录", { n: m.itemCount })}</span>
                        {m.fromAddr && (
                          <span className="break-all">
                            {t("来自 {{a}}", { a: m.fromAddr })}
                          </span>
                        )}
                      </div>
                      {m.error && (
                        <div className="mt-1 whitespace-pre-wrap break-words font-mono text-[10px] leading-relaxed text-rose-300">
                          {m.error}
                        </div>
                      )}
                    </div>
                  ))}
                </div>
              )}
            </Card>
          </div>
        </div>
      </div>

      {/* ------------------------------ 协议速查 ------------------------------ */}
      <div>
        <SectionTitle>{t("协议速查")}</SectionTitle>
        <Card className="card-pad space-y-3">
          <div className="text-[11px] leading-relaxed text-slate-500">
            {t("在邮件主题、正文或 json / csv 附件里写下记录即可；只处理白名单发件人的邮件。提醒邮件的主题本身就是可回复的模板：直接回复即可记账，改主题里的 date / account / pool / tag 即可调整归属。完整规则见 README 与 docs/email-api.md。")}
          </div>

          <div className="grid grid-cols-1 gap-x-4 gap-y-3 xl:grid-cols-2">
            <div className="space-y-1.5">
              <div className="text-[11px] font-medium text-slate-300">
                {t("主题（date / account / pool / tag 等字段）")}
              </div>
              <CodeBlock code={SUBJECT_EXAMPLE} />
              <div className="text-[11px] text-slate-500">
                {t("设置了 token 后主题必须带 [BF1:<token>]：")}
              </div>
              <CodeBlock code={SUBJECT_TOKEN_EXAMPLE} />
              <div className="text-[11px] text-slate-500">
                {t("主题也可以只带金额，例如：")}
              </div>
              <CodeBlock code={SUBJECT_AMOUNT_EXAMPLE} />
            </div>
            <div className="space-y-1.5">
              <div className="text-[11px] font-medium text-slate-300">
                {t("正文（每行一笔：金额 项目，可用 | 追加备注）")}
              </div>
              <CodeBlock code={BODY_EXAMPLE} />
              <div className="text-[11px] font-medium text-slate-300">
                {t("CSV 附件")}
              </div>
              <CodeBlock code={CSV_EXAMPLE} />
              <div className="text-[11px] font-medium text-slate-300">
                {t("JSON 附件")}
              </div>
              <CodeBlock code={JSON_EXAMPLE} />
            </div>
          </div>

          <div className="grid grid-cols-1 gap-x-4 gap-y-1 text-[11px] leading-relaxed text-slate-500 xl:grid-cols-2">
            <div>
              · {t("回复邮件时带 Re: 前缀也能识别；回复提醒时请把内容写在最上方（原邮件引用 / ---- 分隔线之前，之后的内容不会被解析）。")}
            </div>
            <div>
              · {t("日期缺省时使用邮件的发送日期（本地时区）；同一天多封邮件逐封处理，进入缓冲后按发送时间排序。")}
            </div>
            <div>
              · {t("正文行只识别金额、项目、备注；日期、账户、池、tag 取自主题。")}
            </div>
            <div>
              · {t("主题里的字段作为默认值；CSV / JSON 行可用 kind、date、account、tag 等字段覆盖对应字段。")}
            </div>
            <div>
              · {t("仅读取 json / csv 附件，其他附件会被忽略；期货订单仅支持 JSON（含 lines）。")}
            </div>
            <div>· {t("解析出的记录只进入聚合录入缓冲，仍需「确认入库」才写账本。")}</div>
            <div>· {t("完整字段表与限制见 README 与 docs/email-api.md。")}</div>
          </div>
        </Card>
      </div>
    </div>
  );
}

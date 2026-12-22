import { t } from "../lib/i18n";
import { useEffect, useMemo, useState } from "react";
import { useBootstrap, useInvalidateAll } from "../lib/queries";
import { api, errorMessage } from "../lib/ipc";
import { yuan } from "../lib/format";
import { formatMailTime, loadDwimItems, pullMailIntoDwim, saveDwimItems } from "../lib/mail";
import type { DwimItem } from "../lib/mail";
import type { MailSyncMessageView, TagRuleView } from "../lib/types";
import {
  Badge,
  Button,
  Card,
  Empty,
  Field,
  Input,
  Modal,
  MoneyInput,
  SectionTitle,
  toast,
} from "../components/ui";
import {
  CaptureContext,
  SpotForm,
  FuturesForm,
  AccrualForm,
  TransferForm,
  IncomeForm,
  OpeningForm,
  RealizeForm,
} from "./NewEntry";

type DwimKind = "spot" | "futures" | "accrual" | "transfer" | "income" | "opening" | "realize";

const KIND_LABEL: Record<string, string> = {
  spot: "现货",
  futures: "期货",
  accrual: "计提",
  transfer: "转账",
  income: "收入",
  opening: "期初",
  realize: "兑现",
};

const KINDS: DwimKind[] = ["spot", "futures", "accrual", "transfer", "income", "opening", "realize"];

const INNER_TAG = "内转账";
const isInnerTag = (tag: string) => tag.trim() === INNER_TAG;

interface Group {
  key: string;
  kind: string;
  tag: string;
  date: string;
  items: DwimItem[];
  total: number;
}

interface GroupMeta {
  reason: string;
  urgency: string;
  marketPrice: number;
  expectedEffect: string;
  usageMonths: number;
  necessity: string;
  purpose: string;
}

const EMPTY_META: GroupMeta = {
  reason: "",
  urgency: "",
  marketPrice: 0,
  expectedEffect: "",
  usageMonths: 0,
  necessity: "",
  purpose: "",
};

/** 组内 item payload 中第一个 trim 后非空的字符串。 */
function firstTextValue(items: DwimItem[], key: string): string {
  for (const it of items) {
    const v = (it.payload ?? {})[key];
    if (typeof v === "string" && v.trim() !== "") return v.trim();
  }
  return "";
}

/** 组内 item payload 中第一个 > 0 的有限数字（兼容数字字符串）。 */
function firstPositiveNumber(items: DwimItem[], key: string): number {
  for (const it of items) {
    const v = (it.payload ?? {})[key];
    const n = typeof v === "number" ? v : typeof v === "string" && v.trim() !== "" ? Number(v) : 0;
    if (Number.isFinite(n) && n > 0) return n;
  }
  return 0;
}

/**
 * 从组内 item 的 payload 预填 spot 分级元数据：每个字段取第一个非空值。
 * 邮件记录可能自带 reason/urgency/marketPrice/...；用户一旦在界面上改过
 * （写入 metaByKey）仍以 metaByKey 为准。
 */
function metaFromItems(items: DwimItem[]): GroupMeta {
  return {
    reason: firstTextValue(items, "reason"),
    urgency: firstTextValue(items, "urgency"),
    marketPrice: firstPositiveNumber(items, "marketPrice"),
    expectedEffect: firstTextValue(items, "expectedEffect"),
    usageMonths: firstPositiveNumber(items, "usageMonths"),
    necessity: firstTextValue(items, "necessity"),
    purpose: firstTextValue(items, "purpose"),
  };
}

function newId(): string {
  return `${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;
}

function itemDate(it: DwimItem): string {
  const p = (it.payload ?? {}) as Record<string, any>;
  return p.accrualDate ?? p.date ?? "";
}

/** 语义键：只保留会让账本结果不同的字段，宁可拆细也不能合错。 */
function semKey(it: DwimItem): string {
  const p = (it.payload ?? {}) as Record<string, any>;
  switch (it.kind) {
    case "spot":
      // 日期 + 账户 + 池 + 临时 tag + 类型（分级不参与；预算月只在「未来现货」时不同，保留以保证锁月正确）
      return ["spot", it.tag, p.accrualDate, p.accountId, p.pool, p.budgetMonth ?? ""].join("|");
    case "accrual":
      return ["accrual", it.tag, p.accrualDate, p.accountId, p.pool, p.budgetMonth ?? ""].join("|");
    case "transfer":
      return [
        "transfer",
        it.tag,
        p.date,
        p.fromAccountId,
        p.fromPool,
        p.toAccountId,
        p.toPool,
      ].join("|");
    case "income":
      return ["income", it.tag, p.date, p.accountId, p.pool, p.incomeKind ?? ""].join("|");
    case "opening":
      return ["opening", it.tag, p.date, p.accountId, p.pool].join("|");
    case "realize":
      return ["realize", it.tag, p.date, p.accountId, p.month ?? ""].join("|");
    case "futures":
      // 期货本身是完备单元，不聚合
      return `futures|${it.id}`;
    default:
      return `${it.kind}|${it.id}`;
  }
}

function ruleFor(rules: TagRuleView[], amount: number): TagRuleView | undefined {
  if (rules.length === 0) return undefined;
  let chosen = rules[rules.length - 1];
  for (const r of rules) {
    const upper = r.maxAmount == null || amount < r.maxAmount;
    if (amount >= r.minAmount && upper) {
      chosen = r;
      break;
    }
  }
  if (
    chosen &&
    chosen.monthlyLimit != null &&
    chosen.used + 1 > chosen.monthlyLimit &&
    chosen.upgradeTo
  ) {
    const up = rules.find((r) => r.tag === chosen!.upgradeTo);
    if (up) chosen = up;
  }
  return chosen;
}

function FieldInput({
  field,
  meta,
  setMeta,
}: {
  field: string;
  meta: GroupMeta;
  setMeta: (m: GroupMeta) => void;
}) {
  switch (field) {
    case "reason":
      return (
        <Field label={t("消费理由")} required>
          <Input value={meta.reason} onChange={(e) => setMeta({ ...meta, reason: e.target.value })} />
        </Field>
      );
    case "urgency":
      return (
        <Field label={t("时效性")} required>
          <Input
            value={meta.urgency}
            onChange={(e) => setMeta({ ...meta, urgency: e.target.value })}
          />
        </Field>
      );
    case "market_price":
      return (
        <Field label={t("市场均价")} required>
          <MoneyInput
            value={meta.marketPrice}
            onChange={(v) => setMeta({ ...meta, marketPrice: v })}
          />
        </Field>
      );
    case "expected_effect":
      return (
        <Field label={t("预期使用效果")} required>
          <Input
            value={meta.expectedEffect}
            onChange={(e) => setMeta({ ...meta, expectedEffect: e.target.value })}
          />
        </Field>
      );
    case "usage_months":
      return (
        <Field label={t("使用时长")} required>
          <Input
            type="number"
            value={meta.usageMonths || ""}
            onChange={(e) => setMeta({ ...meta, usageMonths: Number(e.target.value) || 0 })}
          />
        </Field>
      );
    case "necessity":
      return (
        <Field label={t("采购必要性")} required>
          <Input
            value={meta.necessity}
            onChange={(e) => setMeta({ ...meta, necessity: e.target.value })}
          />
        </Field>
      );
    case "purpose":
      return (
        <Field label={t("预期目的")} required>
          <Input value={meta.purpose} onChange={(e) => setMeta({ ...meta, purpose: e.target.value })} />
        </Field>
      );
    default:
      return null;
  }
}

export default function Dwim() {
  const boot = useBootstrap();
  const invalidate = useInvalidateAll();
  const accounts = (boot.data?.accounts ?? []).filter((a) => !a.archived);
  const rules = boot.data?.tagRules ?? [];

  const [items, setItems] = useState<DwimItem[]>(() => loadDwimItems());
  useEffect(() => {
    try {
      saveDwimItems(items);
    } catch {
      // 本地存储不可用时保持旧行为：界面仍可编辑，但不落盘（确认入库/同步会另行报错）
    }
  }, [items]);

  const [tagInput, setTagInput] = useState("未分类");
  const [tab, setTab] = useState<DwimKind>("spot");
  const [editingId, setEditingId] = useState<string | null>(null);
  const [metaByKey, setMetaByKey] = useState<Record<string, GroupMeta>>({});
  const [busy, setBusy] = useState(false);
  const [syncing, setSyncing] = useState(false);
  const [confirmClear, setConfirmClear] = useState(false);
  const [mailIssue, setMailIssue] = useState<{
    items: MailSyncMessageView[];
    added: number;
    syncError?: string;
  } | null>(null);

  const editing = editingId ? items.find((i) => i.id === editingId) : undefined;

  const tags = useMemo(() => {
    const set = new Set<string>([INNER_TAG]);
    for (const it of items) set.add(it.tag);
    return [...set];
  }, [items]);

  const groups = useMemo<Group[]>(() => {
    const map = new Map<string, Group>();
    for (const it of items) {
      const key = semKey(it);
      const amount = Number(it.payload?.amount ?? 0);
      const g = map.get(key);
      if (g) {
        g.items.push(it);
        g.total += amount;
      } else {
        map.set(key, {
          key,
          kind: it.kind,
          tag: it.tag,
          date: itemDate(it),
          items: [it],
          total: amount,
        });
      }
    }
    return [...map.values()];
  }, [items]);

  function accountName(id?: string): string {
    return accounts.find((a) => a.id === id)?.name ?? "—";
  }

  function describe(g: Group): string {
    const p = (g.items[0].payload ?? {}) as Record<string, any>;
    const pool = t(p.pool === "oneoff" || p.fromPool === "oneoff" ? "一次性" : "规律");
    if (g.kind === "transfer") {
      const from = accountName(p.fromAccountId);
      const to = accountName(p.toAccountId);
      return `${g.date} · ${g.tag} · ${from} · ${t(p.fromPool === "oneoff" ? "一次性" : "规律")} → ${to} · ${t(
        p.toPool === "oneoff" ? "一次性" : "规律",
      )}`;
    }
    if (g.kind === "realize") {
      return `${g.date} · ${g.tag} · ${accountName(p.accountId)} · ${p.month ?? ""}`;
    }
    if (g.kind === "futures") {
      return p.title ?? t("期货");
    }
    return `${g.date} · ${g.tag} · ${accountName(p.accountId)} · ${pool}`;
  }

  function resetEditing() {
    setEditingId(null);
    setTab("spot");
    setTagInput("未分类");
  }

  function switchTab(k: DwimKind) {
    setEditingId(null);
    setTab(k);
  }

  function capture(kind: string, payload: Record<string, unknown>) {
    const tag = tagInput.trim() || "未分类";
    if (editingId) {
      setItems((prev) =>
        prev.map((it) =>
          it.id === editingId ? { ...it, kind: kind as DwimKind, tag, payload } : it,
        ),
      );
      setEditingId(null);
      toast(t("已更新缓冲行"), "success");
    } else {
      setItems((prev) => [
        ...prev,
        { id: newId(), kind: kind as DwimKind, tag, payload },
      ]);
      toast(t("已加入缓冲（尚未写入账本）"), "success");
    }
  }

  function startEdit(it: DwimItem) {
    setEditingId(it.id);
    setTab((KINDS as string[]).includes(it.kind) ? (it.kind as DwimKind) : "spot");
    setTagInput(it.tag);
  }

  function removeItem(id: string) {
    setItems((prev) => prev.filter((it) => it.id !== id));
    setMetaByKey((prev) => {
      const next = { ...prev };
      for (const k of Object.keys(next)) {
        if (!items.some((it) => it.id !== id && semKey(it) === k)) delete next[k];
      }
      return next;
    });
    if (editingId === id) setEditingId(null);
  }

  function clearAll() {
    if (items.length === 0) return;
    setConfirmClear(true);
  }

  function doClear() {
    setItems([]);
    setMetaByKey({});
    setEditingId(null);
    setConfirmClear(false);
  }

  function itemLine(it: DwimItem): string {
    const p = (it.payload ?? {}) as Record<string, any>;
    const parts = [yuan(Number(p.amount ?? 0))];
    if (p.title) parts.push(String(p.title));
    if (p.reason) parts.push(String(p.reason));
    if (p.note) parts.push(String(p.note));
    return parts.join(" ");
  }

  function itemTitle(it: DwimItem): string {
    const p = (it.payload ?? {}) as Record<string, any>;
    return p.note || p.title || "—";
  }

  async function writeGroup(g: Group) {
    const p = (g.items[0].payload ?? {}) as Record<string, any>;
    const desc = describe(g);
    const noteText = g.items.map(itemLine).join("\n");
    switch (g.kind) {
      case "spot": {
        const meta = metaByKey[g.key] ?? metaFromItems(g.items);
        await api.createSpot({
          accountId: p.accountId,
          amount: g.total,
          pool: p.pool,
          accrualDate: p.accrualDate,
          budgetMonth: p.budgetMonth,
          tag: "auto",
          title: desc,
          reason: meta.reason || null,
          urgency: meta.urgency || null,
          marketPrice: meta.marketPrice || null,
          expectedEffect: meta.expectedEffect || null,
          usageMonths: meta.usageMonths || null,
          necessity: meta.necessity || null,
          purpose: meta.purpose || null,
          note: noteText,
        });
        break;
      }
      case "accrual":
        await api.createAccrual({
          accountId: p.accountId,
          amount: g.total,
          pool: p.pool,
          accrualDate: p.accrualDate,
          budgetMonth: p.budgetMonth,
          title: desc,
          reason: p.reason || null,
          note: noteText,
        });
        break;
      case "transfer":
        await api.createTransfer({
          fromAccountId: p.fromAccountId,
          toAccountId: p.toAccountId,
          amount: g.total,
          fromPool: p.fromPool,
          toPool: p.toPool,
          date: p.date,
          note: noteText,
        });
        break;
      case "income":
        await api.createIncome({
          accountId: p.accountId,
          amount: g.total,
          pool: p.pool,
          incomeKind: p.incomeKind,
          date: p.date,
          title: desc,
          note: noteText,
        });
        break;
      case "opening":
        await api.createOpening({
          accountId: p.accountId,
          pool: p.pool,
          amount: g.total,
          date: p.date,
          note: noteText,
        });
        break;
      case "realize":
        await api.createRealize({
          accountId: p.accountId,
          month: p.month,
          amount: g.total,
          date: p.date,
          note: noteText,
        });
        break;
      default:
        break;
    }
  }

  async function confirmAll() {
    const toWrite = groups.filter((g) => !isInnerTag(g.tag));
    if (toWrite.length === 0) {
      // 只有内转账草稿：直接丢弃
      if (groups.length > 0) {
        setItems([]);
        setMetaByKey({});
        toast(t("内转账只是草稿，已丢弃"), "success");
      }
      return;
    }
    setBusy(true);
    const removed: string[] = [];
    const errors: string[] = [];
    let written = 0;
    for (const g of groups) {
      if (isInnerTag(g.tag)) {
        // 内转账是草稿：确认时直接丢弃，不写任何交易
        removed.push(...g.items.map((i) => i.id));
        continue;
      }
      try {
        if (g.kind === "futures") {
          for (const it of g.items) {
            await api.createFutures(it.payload);
            removed.push(it.id);
            written += 1;
          }
        } else {
          await writeGroup(g);
          removed.push(...g.items.map((i) => i.id));
          written += 1;
        }
      } catch (e) {
        errors.push(`${describe(g)}：${errorMessage(e)}`);
      }
    }
    setItems((prev) => prev.filter((it) => !removed.includes(it.id)));
    setMetaByKey({});
    setBusy(false);
    invalidate();
    if (errors.length > 0) {
      toast(errors[0], "error");
    }
    if (written > 0) {
      toast(t("已写入 {{n}} 笔聚合交易", { n: written }), "success");
    }
  }

  async function syncMail() {
    if (syncing) return;
    setSyncing(true);
    setMailIssue(null);
    try {
      const res = await pullMailIntoDwim();
      // pullMailIntoDwim 已把合并结果写回 localStorage；从缓冲重新加载，保留用户未确认的条目
      setItems(loadDwimItems());
      const failed = (res.sync.messages ?? []).filter((m) => !!m.error);
      if (res.sync.error) toast(res.sync.error, "error");
      if (failed.length > 0) {
        setMailIssue({ items: failed, added: res.added, syncError: res.sync.error ?? undefined });
      } else if (!res.sync.error) {
        if (res.added > 0) {
          toast(t("已从邮件拉入 {{n}} 笔记录（尚未写入账本）", { n: res.added }), "success");
        } else {
          toast(t("没有新的邮件记录"), "info");
        }
      }
      if (res.ackError) {
        toast(
          t("记录已拉入缓冲，但标记邮件已导入失败：{{e}}", { e: res.ackError }),
          "error",
        );
      }
      // 刷新邮件待处理数（没有写账本，但后端 pending 状态已变化）
      invalidate();
    } catch (e) {
      toast(errorMessage(e), "error");
    } finally {
      setSyncing(false);
    }
  }

  const form =
    tab === "spot" ? (
      <SpotForm accounts={accounts} rules={rules} />
    ) : tab === "futures" ? (
      <FuturesForm accounts={accounts} rules={rules} />
    ) : tab === "accrual" ? (
      <AccrualForm accounts={accounts} />
    ) : tab === "transfer" ? (
      <TransferForm accounts={accounts} />
    ) : tab === "income" ? (
      <IncomeForm accounts={accounts} />
    ) : tab === "opening" ? (
      <OpeningForm accounts={accounts} />
    ) : (
      <RealizeForm accounts={accounts} />
    );

  return (
    <div className="space-y-4">
      <div className="space-y-1 text-[12px] leading-relaxed text-slate-400">
        <div>
          {t("聚合录入：按正常方式逐条录入并打一个临时 tag，提交只进入缓冲、不写库；相同语义（类型 / 日期 / 临时 tag / 账户 / 池等）的缓冲行会实时聚合。确认后才会写成正式交易：项目描述为「日期 · tag · 账户 · 池」，原始明细进备注。")}
        </div>
        <div className="text-slate-500">
          {t("邮件同步拉入的待定记录也会进入这个缓冲；同样只有点「确认入库」才会写入账本，不会自动记账。")}
        </div>
      </div>

      <div className="grid grid-cols-1 gap-4 xl:grid-cols-2">
        <div className="space-y-3">
          <Card className="card-pad space-y-3">
            <div className="flex flex-wrap items-end gap-2">
              {KINDS.map((k) => (
                <button
                  key={k}
                  type="button"
                  onClick={() => switchTab(k)}
                  className={
                    "rounded-md border px-2.5 py-1.5 text-[12px] transition-colors " +
                    (tab === k
                      ? "border-sky-500/40 bg-sky-500/10 text-sky-300"
                      : "border-slate-800 text-slate-400 hover:border-slate-700")
                  }
                >
                  {t(KIND_LABEL[k])}
                </button>
              ))}
            </div>
            <Field
              label={t("临时 tag")}
              hint={t("只用于聚合索引和最终项目描述；内转账会在确认时直接丢弃")}
            >
              <Input
                list="dwim-tags"
                className="w-[220px]"
                value={tagInput}
                onChange={(e) => setTagInput(e.target.value)}
              />
              <datalist id="dwim-tags">
                {tags.map((x) => (
                  <option key={x} value={x} />
                ))}
              </datalist>
            </Field>
            {editing && (
              <div className="flex items-center gap-2 text-[11px] text-amber-300">
                <span>{t("正在编辑缓冲行；提交会更新它，不会写库")}</span>
                <Button size="sm" variant="ghost" onClick={resetEditing}>
                  {t("取消编辑")}
                </Button>
              </div>
            )}
          </Card>

          <CaptureContext.Provider value={{ capture, initial: editing?.payload }}>
            <div key={editingId ?? `new-${tab}`}>{form}</div>
          </CaptureContext.Provider>
        </div>

        <div className="space-y-2">
          <div className="flex items-center justify-between">
            <SectionTitle>{t("缓冲 · 实时聚合")}</SectionTitle>
            <div className="flex flex-wrap gap-2">
              <Button size="sm" variant="default" onClick={syncMail} disabled={syncing || busy}>
                {syncing ? t("同步中…") : t("同步邮件")}
              </Button>
              <Button
                size="sm"
                variant="ghost"
                onClick={clearAll}
                disabled={syncing || items.length === 0}
              >
                {t("清空缓冲")}
              </Button>
              <Button
                size="sm"
                variant="primary"
                onClick={confirmAll}
                disabled={busy || syncing || items.length === 0}
              >
                {busy ? t("保存中…") : t("确认入库")}
              </Button>
            </div>
          </div>

          {groups.length === 0 && (
            <Card>
              <Empty title={t("缓冲为空")} hint={t("先在左边录入几条，再回来确认")} />
            </Card>
          )}

          {groups.map((g) => {
            const rule =
              g.kind === "spot" && !isInnerTag(g.tag) ? ruleFor(rules, g.total) : undefined;
            // 项目名由「日期 · tag · 账户 · 池」自动填充，title 必填项天然满足
            const needFields = (rule?.requiredFields ?? []).filter((f) => f !== "title");
            const meta =
              metaByKey[g.key] ?? (g.kind === "spot" ? metaFromItems(g.items) : EMPTY_META);
            return (
              <Card key={g.key} className="space-y-2 px-4 py-3">
                <div className="flex items-start justify-between gap-2">
                  <div className="flex flex-wrap items-center gap-2">
                    <Badge tone="slate">{t(KIND_LABEL[g.kind] ?? g.kind)}</Badge>
                    <span className="text-[12px] text-slate-200">{describe(g)}</span>
                  </div>
                  <div className="flex shrink-0 items-center gap-2">
                    <span className="num text-[11px] text-slate-500">
                      {t("{{n}} 笔 · 合计 {{x}}", { n: g.items.length, x: yuan(g.total) })}
                    </span>
                    {isInnerTag(g.tag) && <Badge tone="amber">{t("草稿，不写入")}</Badge>}
                  </div>
                </div>

                {rule && !isInnerTag(g.tag) && (
                  <div className="text-[11px] text-slate-500">
                    {t("自动分级：{{l}}", { l: t(rule.label) })}
                  </div>
                )}

                <div className="space-y-1">
                  {g.items.map((it) => (
                    <div
                      key={it.id}
                      className="flex items-center justify-between gap-2 rounded border border-slate-800/60 px-2 py-1 text-[11px]"
                    >
                      <span className="num shrink-0 text-slate-500">{itemDate(it)}</span>
                      <span className="flex-1 truncate text-slate-400">{itemTitle(it)}</span>
                      <span className="num shrink-0 text-slate-200">
                        {yuan(Number(it.payload.amount ?? 0))}
                      </span>
                      <Button size="sm" variant="ghost" onClick={() => startEdit(it)}>
                        {t("编辑")}
                      </Button>
                      <Button size="sm" variant="ghost" onClick={() => removeItem(it.id)}>
                        {t("删除")}
                      </Button>
                    </div>
                  ))}
                </div>

                {g.kind !== "futures" && rule && needFields.length > 0 && !isInnerTag(g.tag) && (
                  <Card className="space-y-2 border-slate-800 p-3">
                    <div className="text-[11px] text-amber-300">
                      {t("该聚合交易自动进入「{{l}}」，需要补填：", { l: t(rule.label) })}
                    </div>
                    <div className="grid grid-cols-2 gap-2">
                      {needFields.map((f) => (
                        <FieldInput
                          key={f}
                          field={f}
                          meta={meta}
                          setMeta={(m) => setMetaByKey((prev) => ({ ...prev, [g.key]: m }))}
                        />
                      ))}
                    </div>
                  </Card>
                )}
              </Card>
            );
          })}
        </div>
      </div>

      {confirmClear && (
        <Modal
          open
          title={t("清空缓冲")}
          onClose={() => setConfirmClear(false)}
          footer={
            <>
              <Button onClick={() => setConfirmClear(false)}>{t("取消")}</Button>
              <Button variant="danger" onClick={doClear}>
                {t("确认清空")}
              </Button>
            </>
          }
        >
          <div className="text-[12px] text-slate-400">
            {t("确定清空缓冲？不会写入任何交易。")}
          </div>
        </Modal>
      )}

      {mailIssue && (
        <Modal
          open
          title={t("部分邮件未能处理")}
          onClose={() => setMailIssue(null)}
          width={640}
          footer={<Button onClick={() => setMailIssue(null)}>{t("关闭")}</Button>}
        >
          <div className="space-y-2 text-[12px]">
            {mailIssue.added > 0 && (
              <div className="rounded-md border border-emerald-800/50 bg-emerald-950/20 px-2.5 py-1.5 text-emerald-200">
                {t("已从邮件拉入 {{n}} 笔记录（尚未写入账本）；另有 {{m}} 封邮件处理失败或部分失败：", {
                  n: mailIssue.added,
                  m: mailIssue.items.length,
                })}
              </div>
            )}
            {mailIssue.added === 0 && (
              <div className="text-slate-400">
                {t("有 {{m}} 封邮件处理失败或部分失败：", { m: mailIssue.items.length })}
              </div>
            )}
            {mailIssue.syncError && (
              <div className="whitespace-pre-wrap break-words rounded-md border border-rose-800/50 bg-rose-950/20 px-2.5 py-1.5 text-rose-200">
                {mailIssue.syncError}
              </div>
            )}
            <div className="max-h-[42vh] space-y-1.5 overflow-auto pr-1">
              {mailIssue.items.map((m, i) => (
                <div
                  key={`${m.sentAt ?? ""}-${m.subject}-${i}`}
                  className="rounded-md border border-slate-800/80 px-2.5 py-2"
                >
                  <div className="flex flex-wrap items-center gap-2">
                    <Badge tone={m.status === "partial" ? "amber" : "rose"}>
                      {m.status === "partial" ? t("部分失败") : t("失败")}
                    </Badge>
                    <span className="num text-[11px] text-slate-500">
                      {formatMailTime(m.sentAt)}
                    </span>
                    <span className="min-w-0 flex-1 break-words text-[12px] text-slate-200">
                      {m.subject || t("（无主题）")}
                    </span>
                  </div>
                  <div className="mt-1 whitespace-pre-wrap break-words font-mono text-[11px] leading-relaxed text-rose-300">
                    {m.error}
                  </div>
                </div>
              ))}
            </div>
            <div className="text-[11px] leading-relaxed text-slate-500">
              {t("已解析出的记录会保留在缓冲中；失败邮件请根据错误信息修正后重新发送。")}
            </div>
          </div>
        </Modal>
      )}
    </div>
  );
}

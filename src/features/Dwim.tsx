import { t } from "../lib/i18n";
import { useEffect, useMemo, useState } from "react";
import { useBootstrap, useInvalidateAll } from "../lib/queries";
import { api, errorMessage } from "../lib/ipc";
import { yuan } from "../lib/format";
import type { TagRuleView } from "../lib/types";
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

const KIND_LABEL: Record<DwimKind, string> = {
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
const LS_KEY = "boxfuture.dwim.v1";

interface DwimItem {
  id: string;
  kind: DwimKind;
  tag: string;
  payload: Record<string, any>;
}

interface Group {
  key: string;
  kind: DwimKind;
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

function newId(): string {
  return `${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;
}

function loadItems(): DwimItem[] {
  try {
    const raw = localStorage.getItem(LS_KEY);
    if (!raw) return [];
    const v = JSON.parse(raw);
    return Array.isArray(v) ? v : [];
  } catch {
    return [];
  }
}

function itemDate(it: DwimItem): string {
  const p = it.payload ?? {};
  return p.accrualDate ?? p.date ?? "";
}

/** 语义键：只保留会让账本结果不同的字段，宁可拆细也不能合错。 */
function semKey(it: DwimItem): string {
  const p = it.payload ?? {};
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

  const [items, setItems] = useState<DwimItem[]>(() => loadItems());
  useEffect(() => {
    try {
      localStorage.setItem(LS_KEY, JSON.stringify(items));
    } catch {
      // ignore
    }
  }, [items]);

  const [tagInput, setTagInput] = useState("未分类");
  const [tab, setTab] = useState<DwimKind>("spot");
  const [editingId, setEditingId] = useState<string | null>(null);
  const [metaByKey, setMetaByKey] = useState<Record<string, GroupMeta>>({});
  const [busy, setBusy] = useState(false);
  const [confirmClear, setConfirmClear] = useState(false);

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
    const p = g.items[0].payload ?? {};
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
    setTab(it.kind);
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
    const p = it.payload ?? {};
    const parts = [yuan(Number(p.amount ?? 0))];
    if (p.title) parts.push(String(p.title));
    if (p.reason) parts.push(String(p.reason));
    if (p.note) parts.push(String(p.note));
    return parts.join(" ");
  }

  async function writeGroup(g: Group) {
    const p = g.items[0].payload ?? {};
    const desc = describe(g);
    const noteText = g.items.map(itemLine).join("\n");
    switch (g.kind) {
      case "spot": {
        const meta = metaByKey[g.key] ?? EMPTY_META;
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
      <div className="text-[12px] leading-relaxed text-slate-400">
        {t("聚合录入：按正常方式逐条录入并打一个临时 tag，提交只进入缓冲、不写库；相同语义（类型 / 日期 / 临时 tag / 账户 / 池等）的缓冲行会实时聚合。确认后才会写成正式交易：项目描述为「日期 · tag · 账户 · 池」，原始明细进备注。")}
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
            <div className="flex gap-2">
              <Button size="sm" variant="ghost" onClick={clearAll} disabled={items.length === 0}>
                {t("清空缓冲")}
              </Button>
              <Button
                size="sm"
                variant="primary"
                onClick={confirmAll}
                disabled={busy || items.length === 0}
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
            const meta = metaByKey[g.key] ?? EMPTY_META;
            return (
              <Card key={g.key} className="space-y-2 px-4 py-3">
                <div className="flex items-start justify-between gap-2">
                  <div className="flex flex-wrap items-center gap-2">
                    <Badge tone="slate">{t(KIND_LABEL[g.kind])}</Badge>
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
                      <span className="flex-1 truncate text-slate-400">
                        {it.payload.note || it.payload.title || "—"}
                      </span>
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
    </div>
  );
}

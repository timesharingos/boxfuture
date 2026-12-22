import { t } from "../lib/i18n";
import { useState } from "react";
import { useBootstrap, useInvalidateAll, usePasses } from "../lib/queries";
import { api, errorMessage } from "../lib/ipc";
import { yuan } from "../lib/format";
import type { Pool } from "../lib/types";
import {
  Badge,
  Button,
  Card,
  Empty,
  Field,
  Input,
  Modal,
  MoneyInput,
  Segmented,
  Select,
  Textarea,
  toast,
} from "../components/ui";

const WEEKDAYS = ["周一", "周二", "周三", "周四", "周五", "周六", "周日"];

type Schedule = "daily" | "weekly" | "interval" | "monthly";

function scheduleText(p: { schedule: string; scheduleArg: string }): string {
  switch (p.schedule) {
    case "daily":
      return t("每天");
    case "weekly":
      return t("每周 {{d}}", {
        d: p.scheduleArg
          .split(",")
          .map((n) => t(WEEKDAYS[Number(n) - 1] ?? n))
          .join("、"),
      });
    case "interval":
      return t("每 {{n}} 天", { n: p.scheduleArg });
    case "monthly":
      return t("每月 {{d}} 号", { d: p.scheduleArg.split(",").join("、") });
    default:
      return p.schedule;
  }
}

export default function Passes() {
  const boot = useBootstrap();
  const passes = usePasses();
  const invalidate = useInvalidateAll();
  const [creating, setCreating] = useState(false);

  const accounts = (boot.data?.accounts ?? []).filter((a) => !a.archived);
  const list = passes.data ?? [];

  return (
    <div className="space-y-3">
      <div className="flex items-start justify-between gap-3">
        <div className="text-[12px] leading-relaxed text-slate-400">
          {t("通行证是一组周期计提：创建后把本月剩余的发生日一次性占位（未核销前一直锁着预算），实际金额再通过核销录入。适合每天饭费这类基础账本。")}
        </div>
        <Button variant="primary" onClick={() => setCreating(true)}>
          {t("+ 新建通行证")}
        </Button>
      </div>

      <div className="space-y-2">
        {list.map((p) => (
          <Card key={p.id} className="px-4 py-3">
            <div className="flex items-center justify-between gap-3">
              <div className="flex items-center gap-2">
                <span className="text-[13px] font-medium text-slate-200">{p.name}</span>
                <Badge tone={p.active ? "sky" : "slate"}>
                  {p.active ? t("生效中") : t("已暂停")}
                </Badge>
                <Badge tone="slate">{p.pool === "recurring" ? t("规律") : t("一次性")}</Badge>
              </div>
              <div className="flex gap-1">
                <Button
                  size="sm"
                  variant="ghost"
                  onClick={async () => {
                    try {
                      await api.setPassActive(p.id, !p.active);
                      invalidate();
                    } catch (e) {
                      toast(errorMessage(e), "error");
                    }
                  }}
                >
                  {p.active ? t("暂停") : t("启用")}
                </Button>
                <Button
                  size="sm"
                  variant="ghost"
                  onClick={async () => {
                    try {
                      await api.deletePass(p.id);
                      toast(t("已删除通行证，已生成的计提保留"), "success");
                      invalidate();
                    } catch (e) {
                      toast(errorMessage(e), "error");
                    }
                  }}
                >
                  {t("删除")}
                </Button>
              </div>
            </div>
            <div className="mt-2 flex flex-wrap items-center gap-x-4 gap-y-1 text-[11px] text-slate-500">
              <span>
                {t("账户")}：{p.accountName ?? "—"}
              </span>
              <span>
                {t("每次")} {yuan(p.amount)}
              </span>
              <span>{scheduleText(p)}</span>
              <span>
                {t("本月已生成 {{n}} 笔，共 {{x}}", {
                  n: p.occurrencesThisMonth,
                  x: yuan(p.totalThisMonth),
                })}
              </span>
              <span>{t("起始日")} {p.startDate}</span>
            </div>
            {p.note && <div className="mt-1 text-[11px] text-slate-600">{p.note}</div>}
          </Card>
        ))}
        {list.length === 0 && (
          <Card>
            <Empty title={t("还没有通行证")} hint={t("点右上角新建一个")} />
          </Card>
        )}
      </div>

      {creating && (
        <CreatePassModal
          accounts={accounts}
          onClose={() => setCreating(false)}
          onCreated={() => {
            invalidate();
            setCreating(false);
          }}
        />
      )}
    </div>
  );
}

function CreatePassModal({
  accounts,
  onClose,
  onCreated,
}: {
  accounts: { id: string; name: string }[];
  onClose: () => void;
  onCreated: () => void;
}) {
  const [name, setName] = useState("");
  const [accountId, setAccountId] = useState(accounts[0]?.id ?? "");
  const [pool, setPool] = useState<Pool>("recurring");
  const [amount, setAmount] = useState(0);
  const [schedule, setSchedule] = useState<Schedule>("daily");
  const [weekdays, setWeekdays] = useState<number[]>([1, 2, 3, 4, 5]);
  const [intervalDays, setIntervalDays] = useState("3");
  const [monthDays, setMonthDays] = useState("1");
  const [note, setNote] = useState("");
  const [busy, setBusy] = useState(false);

  function toggleWeekday(d: number) {
    setWeekdays((prev) =>
      prev.includes(d) ? prev.filter((x) => x !== d) : [...prev, d].sort((a, b) => a - b),
    );
  }

  const scheduleArg =
    schedule === "daily"
      ? ""
      : schedule === "weekly"
        ? weekdays.join(",")
        : schedule === "interval"
          ? intervalDays
          : monthDays;

  async function submit() {
    if (!name.trim()) return toast(t("请填写通行证名称"), "error");
    if (!accountId) return toast(t("请选择账户"), "error");
    if (amount <= 0) return toast(t("金额必须大于 0"), "error");
    if (schedule === "weekly" && weekdays.length === 0)
      return toast(t("请选择每周几"), "error");
    setBusy(true);
    try {
      await api.createPass({
        name,
        accountId,
        pool,
        amount,
        schedule,
        scheduleArg,
        note: note || null,
      });
      toast(t("通行证已创建，本月剩余发生日已生成计提"), "success");
      onCreated();
    } catch (e) {
      toast(errorMessage(e), "error");
    } finally {
      setBusy(false);
    }
  }

  return (
    <Modal
      open
      title={t("新建通行证")}
      onClose={onClose}
      width={620}
      footer={
        <>
          <Button onClick={onClose}>{t("取消")}</Button>
          <Button variant="primary" onClick={submit} disabled={busy}>
            {busy ? t("保存中…") : t("创建")}
          </Button>
        </>
      }
    >
      <div className="space-y-3">
        <div className="grid grid-cols-2 gap-3">
          <Field label={t("名称")} required>
            <Input
              value={name}
              placeholder={t("如：饭费")}
              onChange={(e) => setName(e.target.value)}
            />
          </Field>
          <Field label={t("账户")} required>
            <Select value={accountId} onChange={(e) => setAccountId(e.target.value)}>
              {accounts.map((a) => (
                <option key={a.id} value={a.id}>
                  {a.name}
                </option>
              ))}
            </Select>
          </Field>
        </div>

        <div className="grid grid-cols-3 gap-3">
          <Field label={t("预算池")}>
            <Segmented
              value={pool}
              onChange={setPool}
              options={[
                { value: "recurring", label: t("规律预算") },
                { value: "oneoff", label: t("一次性预算") },
              ]}
            />
          </Field>
          <Field label={t("每次金额")} required>
            <MoneyInput value={amount} onChange={setAmount} />
          </Field>
          <Field label={t("周期")} required>
            <Select
              value={schedule}
              onChange={(e) => setSchedule(e.target.value as Schedule)}
            >
              <option value="daily">{t("每天")}</option>
              <option value="weekly">{t("每周几")}</option>
              <option value="interval">{t("每 N 天")}</option>
              <option value="monthly">{t("每月几号")}</option>
            </Select>
          </Field>
        </div>

        {schedule === "weekly" && (
          <Field label={t("每周几")} hint={t("可多选")}>
            <div className="flex flex-wrap gap-1">
              {WEEKDAYS.map((label, i) => {
                const d = i + 1;
                const on = weekdays.includes(d);
                return (
                  <button
                    key={d}
                    type="button"
                    onClick={() => toggleWeekday(d)}
                    className={
                      "rounded border px-2.5 py-1 text-[12px] transition-colors " +
                      (on
                        ? "border-sky-500/50 bg-sky-500/15 text-sky-300"
                        : "border-slate-700 text-slate-400 hover:border-slate-600")
                    }
                  >
                    {t(label)}
                  </button>
                );
              })}
            </div>
          </Field>
        )}

        {schedule === "interval" && (
          <Field label={t("每几天一次")} hint={t("1～366")}>
            <Input
              type="number"
              className="w-[120px]"
              value={intervalDays}
              onChange={(e) => setIntervalDays(e.target.value)}
            />
          </Field>
        )}

        {schedule === "monthly" && (
          <Field
            label={t("每月几号")}
            hint={t("可填多个，用逗号分隔；当月没有该日时夹到月末")}
          >
            <Input
              className="w-[160px]"
              value={monthDays}
              placeholder="1,15"
              onChange={(e) => setMonthDays(e.target.value)}
            />
          </Field>
        )}

        <Field label={t("备注")}>
          <Textarea value={note} onChange={(e) => setNote(e.target.value)} />
        </Field>

        <div className="rounded border border-slate-800 px-3 py-2 text-[11px] leading-relaxed text-slate-500">
          {t("创建后立即生成本月剩余的发生日（从今天开始，不补过去）；之后每个月进入时自动生成整月。暂停或删除只停模板，已生成的计提保留，可在「未来义务」里核销。")}
        </div>
      </div>
    </Modal>
  );
}

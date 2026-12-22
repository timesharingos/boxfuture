import { t } from "./i18n";
import { api, errorMessage } from "./ipc";
import type { MailSyncResult } from "./types";

/**
 * DWIM 预录入缓冲：唯一存放在 localStorage（boxfuture.dwim.v1）里的待定记录。
 * 邮件同步只会把待定记录合并进这里，绝不会自动写账本；写账本仍由「确认入库」走
 * 现有的 api.create* 完成。
 */
export const DWIM_LS_KEY = "boxfuture.dwim.v1";
/**
 * 已从邮件拉入过缓冲的 id 墓碑。ack 失败时后端仍会返回同 id；只要用户已经在 DWIM
 * 里确认/删除过这些记录，墓碑可防止它们下次同步被再次加入缓冲、造成重复记账。
 */
const DWIM_MAIL_SEEN_KEY = "boxfuture.dwim.mailseen.v1";

export interface DwimItem {
  id: string;
  kind: string;
  tag: string;
  payload: Record<string, unknown>;
}

/** 读取本地缓冲；损坏或缺失时返回空数组（与旧版 Dwim 的容错行为一致）。 */
export function loadDwimItems(): DwimItem[] {
  try {
    const raw = localStorage.getItem(DWIM_LS_KEY);
    if (!raw) return [];
    const v: unknown = JSON.parse(raw);
    if (!Array.isArray(v)) return [];
    return v
      .filter((x): x is Record<string, unknown> => !!x && typeof x === "object")
      .map((x) => ({
        id: typeof x.id === "string" ? x.id : "",
        kind: typeof x.kind === "string" ? x.kind : "spot",
        tag: typeof x.tag === "string" ? x.tag : "",
        payload:
          x.payload && typeof x.payload === "object"
            ? (x.payload as Record<string, unknown>)
            : {},
      }))
      .filter((it) => it.id !== "");
  } catch {
    return [];
  }
}

/** 写回本地缓冲；写失败会抛错（调用方不应静默忽略，也不能在写失败后 ack 邮件）。 */
export function saveDwimItems(items: DwimItem[]): void {
  try {
    localStorage.setItem(DWIM_LS_KEY, JSON.stringify(items));
  } catch (e) {
    throw new Error(t("写入本地缓冲失败：{{e}}", { e: errorMessage(e) }));
  }
}

function loadMailSeen(): Set<string> {
  try {
    const raw = localStorage.getItem(DWIM_MAIL_SEEN_KEY);
    if (!raw) return new Set();
    const v: unknown = JSON.parse(raw);
    if (!Array.isArray(v)) return new Set();
    return new Set(v.filter((x): x is string => typeof x === "string" && x !== ""));
  } catch {
    return new Set();
  }
}

function saveMailSeen(seen: Set<string>): void {
  try {
    localStorage.setItem(DWIM_MAIL_SEEN_KEY, JSON.stringify([...seen]));
  } catch (e) {
    throw new Error(t("写入邮件拉入记录失败：{{e}}", { e: errorMessage(e) }));
  }
}

export interface PullMailResult {
  sync: MailSyncResult;
  /** 新加入缓冲的条数（已存在同 id 的不重复添加） */
  added: number;
  /** 合并后缓冲里的总条数 */
  bufferCount: number;
  /** 已写入缓冲但 ack 失败时的错误（下次同步会再次返回这些 pending，不会丢） */
  ackError?: string;
}

/**
 * 同步邮件并拉入 DWIM 缓冲。
 *
 * 1. 调 sync_mail() 拿到后端解析出的 pending 记录（失败直接抛错）；
 * 2. 按 id 去重后合并进本地缓冲并写回（写失败直接抛错，且不 ack，避免丢记录）；
 * 3. 对所有返回的 pending id 调 mail_ack（包括已在缓冲中的，例如上次 ack 失败）；
 *    ack 失败不丢缓冲，只返回 ackError。
 *
 * 即使 sync.error 非空，也会合并并 ack 已经解析出来的 items。
 */
export async function pullMailIntoDwim(): Promise<PullMailResult> {
  const sync = await api.syncMail();
  const items = sync.items ?? [];
  const existing = loadDwimItems();
  const seen = loadMailSeen();
  const known = new Set([...existing.map((it) => it.id), ...seen]);
  const addedItems: DwimItem[] = [];
  for (const it of items) {
    if (!it || typeof it.id !== "string" || it.id === "") continue;
    if (known.has(it.id)) continue;
    known.add(it.id);
    addedItems.push({
      id: it.id,
      kind: typeof it.kind === "string" ? it.kind : "spot",
      tag: typeof it.tag === "string" ? it.tag : "",
      payload: it.payload ?? {},
    });
  }

  let bufferCount = existing.length;
  if (addedItems.length > 0) {
    const next = [...existing, ...addedItems];
    // 写失败会抛错：不 ack，pending 留在后端等下次同步重试。
    saveDwimItems(next);
    bufferCount = next.length;
  }

  // 记录墓碑后再 ack：即使 ack 失败、或用户随后确认/清空了缓冲，下次同步返回的
  // 同 id pending 也不会再次被加入缓冲。墓碑写入失败则不 ack，下次同步重试。
  const returnedIds = new Set(
    items
      .map((it) => it?.id)
      .filter((id): id is string => typeof id === "string" && id !== ""),
  );
  if (returnedIds.size > 0) {
    const nextSeen = new Set(seen);
    for (const id of returnedIds) nextSeen.add(id);
    saveMailSeen(nextSeen);
  }

  // 所有返回的 pending 都要 ack；用 Set 去重，避免重复 id 让后端计数/校验出问题。
  const ids = [...returnedIds];
  // 后端 mail_ack 单次最多接受 1000 个 id；超过时分批确认，避免整批失败。
  // 中途失败立即停止：未确认的 pending 下次同步仍会返回同 id，前端去重后补 ack。
  const ACK_BATCH_SIZE = 1000;
  let ackError: string | undefined;
  for (let i = 0; i < ids.length; i += ACK_BATCH_SIZE) {
    try {
      await api.mailAck(ids.slice(i, i + ACK_BATCH_SIZE));
    } catch (e) {
      ackError = errorMessage(e);
      break;
    }
  }

  // ack 期间用户可能仍在编辑/新增/清空缓冲，期间对 localStorage 的写入可能覆盖掉
  // 本次刚并入的记录。这里重新读取当前缓冲，把「已返回但已不在缓冲里」的记录补回去
  // （不覆盖用户的新增/修改，也不重复添加）；正常情况下 missing 为空，无需再次写入。
  const current = loadDwimItems();
  const currentIds = new Set(current.map((it) => it.id));
  const missing = addedItems.filter((it) => !currentIds.has(it.id));
  if (missing.length > 0) {
    saveDwimItems([...current, ...missing]);
    bufferCount = current.length + missing.length;
  } else {
    bufferCount = current.length;
  }

  return ackError
    ? { sync, added: addedItems.length, bufferCount, ackError }
    : { sync, added: addedItems.length, bufferCount };
}

/** 把后端返回的时间串裁成「YYYY-MM-DD HH:MM:SS」展示（空值显示 —）。 */
export function formatMailTime(value: string | null | undefined): string {
  if (!value) return "—";
  const s = String(value).trim();
  if (!s) return "—";
  const out = s
    .replace("T", " ")
    .replace(/(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2})$/, "");
  return out.slice(0, 19);
}

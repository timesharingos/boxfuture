//! `[BF1]` subject/body/attachment protocol.
//!
//! Pure parsing (no DB, no network, no file IO): turns an e-mail subject, plain-text
//! body and CSV/JSON data attachments into [`RawRecord`]s. Field-level business
//! validation (accounts, dates, money bounds, kind-specific requirements) happens in
//! `mail::map`; this module only extracts and normalises structure.
//!
//! Precedence for records: row > attachment-level defaults (JSON only) > subject.
//! Data attachments (CSV/JSON) are preferred over the plain-text body; the body is
//! ignored whenever at least one data attachment is present (even if that attachment
//! fails to parse). When there are no data attachments and the body yields neither a
//! record nor an error, a subject-only record is produced if the subject carries
//! `amount`, `total` or `deposit`.
//!
//! Error strings are user-facing (Chinese) and carry an origin such as `正文第 2 行`,
//! `附件 records.csv 第 3 行`, `附件 x.json 第 1 条` or `主题`; a failed row is skipped
//! while other rows are kept. No input can panic this module.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use crate::mail::mime::{decode_text, MailAttachment};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubjectInfo {
    /// Optional verification token from `[BF1:<token>]`.
    pub token: Option<String>,
    /// Canonical kind: spot | accrual | transfer | income | opening | realize | futures.
    pub kind: String,
    /// Temporary DWIM tag (`tag=...`), if present.
    pub tag: Option<String>,
    /// Canonical field name -> value (subject defaults).
    pub fields: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawRecord {
    /// Canonical kind; `None` means "use the subject kind".
    pub kind: Option<String>,
    pub tag: Option<String>,
    /// Canonical field name -> string value. `lines` (futures) is stored as a JSON string.
    pub fields: BTreeMap<String, String>,
    /// Human-readable origin, e.g. "主题", "正文第 2 行", "附件 records.csv 第 3 行".
    pub origin: String,
}

#[derive(Debug, Clone, Default)]
pub struct ParsedRecords {
    pub records: Vec<RawRecord>,
    pub errors: Vec<String>,
}

// ---------------------------------------------------------------------------
// Limits / constants
// ---------------------------------------------------------------------------

const MAX_DATA_ATTACHMENTS: usize = 5;
const MAX_ATTACHMENT_BYTES: usize = 1024 * 1024;
const MAX_ROWS_PER_ATTACHMENT: usize = 500;
const MAX_TOTAL_RECORDS: usize = 1000;

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

/// Trim a field value; empty/whitespace-only means "unset".
fn clean_value(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    }
}

/// Shorten a value for an error message (char-safe).
fn clip(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

// ---------------------------------------------------------------------------
// Keys / kinds
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyTarget {
    Field(&'static str),
    Kind,
    Tag,
    Unknown,
}

/// Normalise a key: trim, lowercase, remove `_`, `-` and all whitespace.
fn normalize_key(raw: &str) -> String {
    raw.trim()
        .chars()
        .filter(|c| *c != '_' && *c != '-' && !c.is_whitespace())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

fn canonical_field(norm: &str) -> Option<&'static str> {
    match norm {
        "date" | "accrualdate" | "日期" => Some("date"),
        "account" | "账户" => Some("account"),
        "pool" | "预算池" => Some("pool"),
        "tag" | "标签" | "临时tag" | "临时标签" => Some("tag"),
        "amount" | "金额" => Some("amount"),
        "title" | "标题" | "项目" => Some("title"),
        "note" | "备注" => Some("note"),
        "reason" | "消费理由" | "理由" | "原因" => Some("reason"),
        "urgency" | "时效性" | "时效" => Some("urgency"),
        "marketprice" | "市场均价" => Some("marketPrice"),
        "expectedeffect" | "预期使用效果" => Some("expectedEffect"),
        "usagemonths" | "使用时长" => Some("usageMonths"),
        "necessity" | "采购必要性" => Some("necessity"),
        "purpose" | "预期目的" => Some("purpose"),
        "budgetmonth" | "预算归属月" | "锁定月份" => Some("budgetMonth"),
        "incomekind" | "收入类型" => Some("incomeKind"),
        "fromaccount" | "转出账户" => Some("fromAccount"),
        "frompool" | "转出预算池" => Some("fromPool"),
        "toaccount" | "转入账户" => Some("toAccount"),
        "topool" | "转入预算池" => Some("toPool"),
        "month" | "预算月" | "月份" => Some("month"),
        "balanceaccount" | "尾款账户" => Some("balanceAccount"),
        "balancepool" | "尾款预算池" => Some("balancePool"),
        "balancemonth" | "尾款月" => Some("balanceMonth"),
        "deposit" | "定金" => Some("deposit"),
        "total" | "订单总额" | "总额" => Some("total"),
        "vendorname" | "供应商" => Some("vendorName"),
        "currency" | "原币种" => Some("currency"),
        "fxrate" | "汇率" => Some("fxRate"),
        "originaltotal" | "原币金额" => Some("originalTotal"),
        "orderdeadline" | "截单日" => Some("orderDeadline"),
        "lines" | "明细" => Some("lines"),
        _ => None,
    }
}

/// Resolve a raw key to a canonical field / `kind` / `tag`.
///
/// `allow_kind` is `true` for CSV headers and JSON objects (where `kind` may override
/// the subject kind) and `false` for the subject itself (where `kind=` is an unknown
/// field and must be reported as an error).
fn resolve_key(raw: &str, allow_kind: bool) -> KeyTarget {
    let norm = normalize_key(raw);
    if norm.is_empty() {
        return KeyTarget::Unknown;
    }
    if allow_kind && norm == "kind" {
        return KeyTarget::Kind;
    }
    match canonical_field(&norm) {
        Some("tag") => KeyTarget::Tag,
        Some(field) => KeyTarget::Field(field),
        None => KeyTarget::Unknown,
    }
}

/// Map a kind token (English or Chinese alias, case-insensitive) to its canonical name.
fn canonical_kind(raw: &str) -> Option<&'static str> {
    let lower = raw.trim().to_ascii_lowercase();
    match lower.as_str() {
        "spot" | "现货" | "消费" | "支出" => Some("spot"),
        "accrual" | "计提" => Some("accrual"),
        "transfer" | "转账" => Some("transfer"),
        "income" | "收入" => Some("income"),
        "opening" | "期初" => Some("opening"),
        "realize" | "兑现" => Some("realize"),
        "futures" | "期货" => Some("futures"),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Subject parsing
// ---------------------------------------------------------------------------

/// Strip one leading reply prefix (`Re:`, `RE:`, `回复:`, `答复:`; ASCII or full-width
/// colon). Returns the remaining slice if a prefix matched. `Fwd:` / `转发:` are NOT
/// stripped.
fn strip_reply_prefix(s: &str) -> Option<&str> {
    let bytes = s.as_bytes();
    if bytes.len() >= 3
        && bytes[0].eq_ignore_ascii_case(&b'r')
        && bytes[1].eq_ignore_ascii_case(&b'e')
    {
        let rest = &s[2..];
        if let Some(after) = rest.strip_prefix(':').or_else(|| rest.strip_prefix('：')) {
            return Some(after);
        }
    }
    for prefix in ["回复", "答复"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            if let Some(after) = rest.strip_prefix(':').or_else(|| rest.strip_prefix('：')) {
                return Some(after);
            }
        }
    }
    None
}

/// Parse a subject after RFC 2047 decoding. Strips leading Re:/回复: prefixes.
///
/// Errors are whole-message subject protocol errors: missing `[BF1]` marker, malformed
/// marker/token, unknown kind, unknown field, or a field without `=`.
pub fn parse_subject(raw: &str) -> Result<SubjectInfo, String> {
    let mut s = raw.trim().trim_start_matches('\u{feff}');
    loop {
        let trimmed = s.trim_start();
        match strip_reply_prefix(trimmed) {
            Some(rest) => s = rest.trim_start(),
            None => {
                s = trimmed;
                break;
            }
        }
    }

    if !s.starts_with('[') {
        return Err("主题未以 [BF1] 开头".to_string());
    }
    let Some(close) = s.find(']') else {
        return Err("主题缺少 [BF1] 标记".to_string());
    };
    let tag_content = &s[1..close];
    let after = &s[close + 1..];

    // The marker must be followed by whitespace, `|` or the end of the subject.
    match after.chars().next() {
        None => {}
        Some(c) if c.is_whitespace() || c == '|' => {}
        Some(_) => return Err("主题未以 [BF1] 标记开头（标记后应为空白或 |）".to_string()),
    }

    // `[BF1]` or `[BF1:<token>]` (BF1 case-insensitive).
    let tc = tag_content.trim();
    let is_bf1 = tc
        .get(..3)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("bf1"));
    if !is_bf1 {
        return Err("主题未以 [BF1] 开头".to_string());
    }
    let rem = tc[3..].trim();
    let token = if rem.is_empty() {
        None
    } else if let Some(rest) = rem.strip_prefix(':') {
        let t = rest.trim();
        if t.is_empty() {
            return Err("主题标记中的 token 不能为空".to_string());
        }
        Some(t.to_string())
    } else {
        return Err("主题的 [BF1] 标记格式无效（应为 [BF1] 或 [BF1:token]）".to_string());
    };

    // After the marker: optional whitespace and `|` separators, then the kind.
    let mut cursor = after.trim_start();
    while let Some(rest) = cursor.strip_prefix('|') {
        cursor = rest.trim_start();
    }
    if cursor.is_empty() {
        return Err("主题缺少记录类型（kind）".to_string());
    }
    let kind_end = cursor
        .find(|c: char| c.is_whitespace() || c == '|')
        .unwrap_or(cursor.len());
    let kind_tok = &cursor[..kind_end];
    let kind = canonical_kind(kind_tok)
        .ok_or_else(|| format!("主题包含未知类型：{}", clip(kind_tok, 40)))?;
    let mut rest = &cursor[kind_end..];

    let mut info = SubjectInfo {
        token,
        kind: kind.to_string(),
        tag: None,
        fields: BTreeMap::new(),
    };

    loop {
        // Skip whitespace and empty `|` segments.
        let mut cur = rest.trim_start();
        while let Some(r) = cur.strip_prefix('|') {
            cur = r.trim_start();
        }
        if cur.is_empty() {
            break;
        }
        // Key runs up to `=` or `|`.
        let key_end = cur
            .find(|c: char| c == '=' || c == '|')
            .unwrap_or(cur.len());
        let key_raw = cur[..key_end].trim();
        if key_end >= cur.len() || cur.as_bytes()[key_end] != b'=' {
            return Err(format!("主题字段格式错误（缺少 =）：{}", clip(key_raw, 40)));
        }
        let after_eq = &cur[key_end + 1..];
        let (value, next) = parse_subject_value(after_eq);
        rest = next;
        if key_raw.is_empty() {
            return Err("主题字段名不能为空".to_string());
        }
        match resolve_key(key_raw, false) {
            KeyTarget::Unknown => {
                return Err(format!("主题包含未知字段：{}", clip(key_raw, 40)));
            }
            KeyTarget::Field(field) => {
                if value.is_empty() {
                    info.fields.remove(field);
                } else {
                    info.fields.insert(field.to_string(), value);
                }
            }
            KeyTarget::Tag => {
                if value.is_empty() {
                    info.tag = None;
                } else {
                    info.tag = Some(value);
                }
            }
            KeyTarget::Kind => {
                // `kind` is never accepted as a subject key; resolve_key(_, false) maps it
                // to Unknown, so this arm is unreachable in practice.
                return Err("主题包含未知字段：kind".to_string());
            }
        }
    }

    Ok(info)
}

/// Parse one subject value starting right after `=`. Returns `(value, remaining_input)`.
///
/// - `"..."` / `'...'` wrapping the whole value: outer quotes are removed, `\"`, `\\`
///   and `\'` escapes are resolved, and `|` inside the quotes is literal.
/// - Unquoted values: read up to the next `|`, trimmed; quotes are kept literally.
/// - A quoted value followed by non-separator junk is treated as unquoted (kept raw).
fn parse_subject_value(s: &str) -> (String, &str) {
    let trimmed = s.trim_start();
    if let Some(quote) = trimmed.chars().next().filter(|c| *c == '"' || *c == '\'') {
        if let Some((val, after_quote)) = parse_quoted_value(trimmed, quote) {
            let after_trim = after_quote.trim_start();
            if after_trim.is_empty() {
                return (val.trim().to_string(), "");
            }
            if let Some(next) = after_trim.strip_prefix('|') {
                return (val.trim().to_string(), next);
            }
            // Trailing junk after the closing quote: not a whole-value quote.
        }
    }
    let end = s.find('|').unwrap_or(s.len());
    let raw = s[..end].trim().to_string();
    let next = if end < s.len() { &s[end + 1..] } else { "" };
    (raw, next)
}

/// Parse a quoted value starting at `s` (which begins with `quote`). Returns the unescaped
/// inner text and the slice after the closing quote, or `None` if the quote is unclosed.
fn parse_quoted_value<'a>(s: &'a str, quote: char) -> Option<(String, &'a str)> {
    let start = quote.len_utf8();
    let mut out = String::new();
    let mut chars = s[start..].char_indices();
    while let Some((idx, ch)) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some((_, next)) => {
                    if next == quote || next == '\\' || next == '"' || next == '\'' {
                        out.push(next);
                    } else {
                        // Keep unknown escapes literally (e.g. Windows paths `C:\temp`).
                        out.push('\\');
                        out.push(next);
                    }
                }
                None => out.push('\\'),
            }
        } else if ch == quote {
            let after = &s[start + idx + ch.len_utf8()..];
            return Some((out, after));
        } else {
            out.push(ch);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Record assembly (shared by body / CSV / JSON / subject-only paths)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
struct RowData {
    kind: Option<String>,
    tag: Option<String>,
    fields: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default)]
struct Base {
    kind: String,
    tag: Option<String>,
    fields: BTreeMap<String, String>,
}

struct Ctx {
    base: Base,
    sent_date: String,
    out: ParsedRecords,
    stop: bool,
    cap_reported: bool,
}

impl Ctx {
    fn new(subject: &SubjectInfo, sent_date: &str) -> Self {
        let mut tag = subject.tag.as_deref().and_then(clean_value);
        let mut fields: BTreeMap<String, String> = BTreeMap::new();
        for (raw_key, raw_val) in &subject.fields {
            let Some(val) = clean_value(raw_val) else {
                continue;
            };
            match resolve_key(raw_key, false) {
                KeyTarget::Field(f) => {
                    fields.insert(f.to_string(), val);
                }
                KeyTarget::Tag => {
                    if tag.is_none() {
                        tag = Some(val);
                    }
                }
                // `kind` / unknown keys never belong in `fields`.
                _ => {}
            }
        }
        // Defensive: `tag` / `kind` are never fields.
        fields.remove("tag");
        fields.remove("kind");
        Ctx {
            base: Base {
                kind: subject.kind.trim().to_string(),
                tag,
                fields,
            },
            sent_date: sent_date.trim().to_string(),
            out: ParsedRecords::default(),
            stop: false,
            cap_reported: false,
        }
    }

    /// Merge subject < defaults < row, validate the kind, and append a record.
    ///
    /// Returns `true` when parsing may continue; `false` when the global record cap was
    /// reached (an error has been recorded and `stop` is set).
    fn emit_record(
        &mut self,
        origin: &str,
        defaults: Option<&RowData>,
        row: Option<&RowData>,
    ) -> bool {
        if self.stop {
            return false;
        }

        // Final kind: row > defaults > subject.
        let kind_raw: Option<&str> = row
            .and_then(|r| r.kind.as_deref())
            .or_else(|| defaults.and_then(|d| d.kind.as_deref()))
            .or_else(|| {
                let k = self.base.kind.as_str();
                if k.is_empty() {
                    None
                } else {
                    Some(k)
                }
            });
        let kind = match kind_raw {
            Some(k) => match canonical_kind(k) {
                Some(c) => c.to_string(),
                None => {
                    self.out
                        .errors
                        .push(format!("{}：未知的记录类型：{}", origin, clip(k, 40)));
                    return true;
                }
            },
            None => {
                self.out.errors.push(format!("{}：缺少记录类型", origin));
                return true;
            }
        };

        // Final tag: row > defaults > subject; trimmed, empty = unset.
        let tag = row
            .and_then(|r| r.tag.clone())
            .or_else(|| defaults.and_then(|d| d.tag.clone()))
            .or_else(|| self.base.tag.clone())
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());

        // Fields: subject < defaults < row.
        let mut fields = self.base.fields.clone();
        if let Some(d) = defaults {
            for (k, v) in &d.fields {
                let t = v.trim();
                if !t.is_empty() {
                    fields.insert(k.clone(), t.to_string());
                }
            }
        }
        if let Some(r) = row {
            for (k, v) in &r.fields {
                let t = v.trim();
                if !t.is_empty() {
                    fields.insert(k.clone(), t.to_string());
                }
            }
        }
        fields.remove("tag");
        fields.remove("kind");

        // Trim all values and drop empties; then make sure `date` exists.
        let mut cleaned: BTreeMap<String, String> = BTreeMap::new();
        for (k, v) in fields {
            let t = v.trim();
            if !t.is_empty() {
                cleaned.insert(k, t.to_string());
            }
        }
        if !cleaned.contains_key("date") {
            cleaned.insert("date".to_string(), self.sent_date.clone());
        }

        if self.out.records.len() >= MAX_TOTAL_RECORDS {
            if !self.cap_reported {
                self.cap_reported = true;
                self.out.errors.push(format!(
                    "{}：累计记录超过 {} 条上限，已停止解析",
                    origin, MAX_TOTAL_RECORDS
                ));
            }
            self.stop = true;
            return false;
        }

        self.out.records.push(RawRecord {
            kind: Some(kind),
            tag,
            fields: cleaned,
            origin: origin.to_string(),
        });
        true
    }
}

// ---------------------------------------------------------------------------
// Body parsing
// ---------------------------------------------------------------------------

fn starts_with_ascii_ci(s: &str, prefix: &str) -> bool {
    s.get(..prefix.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
}

fn ends_with_ascii_ci(s: &str, suffix: &str) -> bool {
    if s.len() < suffix.len() {
        return false;
    }
    // Both are expected to end on char boundaries.
    s.get(s.len() - suffix.len()..)
        .is_some_and(|p| p.eq_ignore_ascii_case(suffix))
}

/// A line that marks the start of quoted original mail: parsing stops here.
fn is_stop_line(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() {
        return false;
    }
    if t.starts_with('>') {
        return true;
    }
    if t.starts_with("---") || t.starts_with("___") {
        return true;
    }
    if t.starts_with("发件人:") || t.starts_with("发件人：") {
        return true;
    }
    if starts_with_ascii_ci(t, "from:") || starts_with_ascii_ci(t, "from：") {
        return true;
    }
    if let Some(rest) = t.strip_prefix('在') {
        if rest.chars().next().is_some_and(|c| c.is_whitespace())
            && (t.contains("写道") || t.contains("寫道"))
        {
            return true;
        }
    }
    if starts_with_ascii_ci(t, "on ") {
        let tl = t.trim_end();
        if ends_with_ascii_ci(tl, "wrote:") || ends_with_ascii_ci(tl, "wrote：") {
            return true;
        }
    }
    false
}

/// Split `金额 标题` at the first whitespace run. Title keeps its internal spacing.
///
/// A currency symbol separated from the number by whitespace (`¥ 1,280.00 外套`) is
/// still treated as part of the amount.
fn split_amount_title(s: &str) -> (&str, String) {
    let s = s.trim();
    let Some(pos) = s.find(char::is_whitespace) else {
        return (s, String::new());
    };
    let first = &s[..pos];
    if first == "¥" || first == "￥" {
        let rest = s[pos..].trim_start();
        if rest.is_empty() {
            return (s, String::new());
        }
        match rest.find(char::is_whitespace) {
            Some(pos2) => {
                let amount_end = s.len() - rest.len() + pos2;
                (&s[..amount_end], rest[pos2..].trim().to_string())
            }
            None => (s, String::new()),
        }
    } else {
        (first, s[pos..].trim().to_string())
    }
}

/// Join the remainder of a `|`-separated line into a note, trimming each part and
/// dropping trailing empty parts. Internal `|` are joined with `" | "`.
fn join_note(parts: &[&str]) -> String {
    let mut vals: Vec<&str> = parts.iter().map(|p| p.trim()).collect();
    while vals.last().is_some_and(|v| v.is_empty()) {
        vals.pop();
    }
    vals.join(" | ").trim().to_string()
}

/// Split one body line into `(amount, title, note)`.
///
/// Supported forms (all may carry a note after `|`):
/// - `35 午饭`            -> amount=35, title=午饭
/// - `35 | 午饭 | 备注`   -> amount=35, title=午饭, note=备注
/// - `18 咖啡 | 便利店`   -> amount=18, title=咖啡, note=便利店
/// - `35 午饭 | 备注`     -> amount=35, title=午饭, note=备注
///
/// Rule: split on `|`. If the first segment contains whitespace it is `金额 标题` and
/// the remaining segments form the note; otherwise the first segment is the amount,
/// the second is the title and the rest form the note.
fn split_body_line(line: &str) -> (String, String, String) {
    if line.contains('|') {
        let parts: Vec<&str> = line.split('|').collect();
        let first = parts.first().map(|s| s.trim()).unwrap_or("");
        if first.chars().any(|c| c.is_whitespace()) {
            let (amt, title) = split_amount_title(first);
            let note = join_note(&parts[1..]);
            return (amt.to_string(), title, note);
        }
        let amount = first.to_string();
        let title = parts
            .get(1)
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        let note = if parts.len() > 2 {
            join_note(&parts[2..])
        } else {
            String::new()
        };
        return (amount, title, note);
    }
    let (amt, title) = split_amount_title(line.trim());
    (amt.to_string(), title, String::new())
}

/// Does this token look like a positive amount?
///
/// Accepts an optional `¥`/`￥` prefix, optional `+`, thousands separators in proper
/// 3-digit groups, and an optional decimal part. Rejects negative numbers, zero and
/// anything with stray characters. (Precision/bounds are validated later by `map`.)
fn looks_like_positive_amount(raw: &str) -> bool {
    let mut s = raw.trim();
    if s.is_empty() {
        return false;
    }
    if let Some(rest) = s.strip_prefix('¥').or_else(|| s.strip_prefix('￥')) {
        s = rest.trim_start();
    }
    if s.starts_with('-') || s.starts_with('−') {
        return false;
    }
    if let Some(rest) = s.strip_prefix('+') {
        s = rest.trim();
    }
    if s.is_empty() {
        return false;
    }
    let (int_part, frac_part) = match s.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (s, None),
    };
    if int_part.is_empty() {
        return false;
    }
    if int_part.contains(',') {
        let mut groups = int_part.split(',');
        let Some(first) = groups.next() else {
            return false;
        };
        if first.is_empty() || first.len() > 3 || !first.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        for g in groups {
            if g.len() != 3 || !g.bytes().all(|b| b.is_ascii_digit()) {
                return false;
            }
        }
    } else if !int_part.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    if let Some(frac) = frac_part {
        if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
    }
    // Reject zero (`0`, `0.00`, `¥0`, ...).
    let nonzero = int_part.bytes().any(|b| matches!(b, b'1'..=b'9'))
        || frac_part.is_some_and(|f| f.bytes().any(|b| matches!(b, b'1'..=b'9')));
    nonzero
}

fn parse_body_text(ctx: &mut Ctx, body: &str) {
    let normalized = body.replace("\r\n", "\n").replace('\r', "\n");
    for (idx, raw_line) in normalized.split('\n').enumerate() {
        if ctx.stop {
            break;
        }
        let line_no = idx + 1;
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if is_stop_line(line) {
            break;
        }
        // Lines without any ASCII digit are chatter / signatures: ignore silently.
        if !line.bytes().any(|b| b.is_ascii_digit()) {
            continue;
        }
        let origin = format!("正文第 {} 行", line_no);
        let (amount_raw, title_raw, note_raw) = split_body_line(line);
        let amount = amount_raw.trim();
        if !looks_like_positive_amount(amount) {
            let detail = if amount.is_empty() {
                "为空".to_string()
            } else {
                format!(
                    "“{}”格式无效（应为正数，可带 ¥/￥、千分位逗号和小数）",
                    clip(amount, 32)
                )
            };
            ctx.out.errors.push(format!("{}：金额{}", origin, detail));
            continue;
        }
        let mut row = RowData::default();
        row.fields.insert("amount".to_string(), amount.to_string());
        let title = title_raw.trim();
        if !title.is_empty() {
            row.fields.insert("title".to_string(), title.to_string());
        }
        let note = note_raw.trim();
        if !note.is_empty() {
            row.fields.insert("note".to_string(), note.to_string());
        }
        if !ctx.emit_record(&origin, None, Some(&row)) {
            break;
        }
    }
}

// ---------------------------------------------------------------------------
// Data attachment detection
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DataKind {
    Csv,
    Json,
}

fn data_attachment_kind(att: &MailAttachment) -> Option<DataKind> {
    let name = att.file_name.trim().to_ascii_lowercase();
    if name.ends_with(".csv") {
        return Some(DataKind::Csv);
    }
    if name.ends_with(".json") {
        return Some(DataKind::Json);
    }
    let mime = att
        .mime
        .trim()
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match mime.as_str() {
        "text/csv" | "application/csv" => Some(DataKind::Csv),
        "application/json" | "text/json" => Some(DataKind::Json),
        _ => None,
    }
}

fn attachment_label(att: &MailAttachment) -> String {
    let name = att.file_name.trim();
    if name.is_empty() {
        "未命名附件".to_string()
    } else {
        name.to_string()
    }
}

// ---------------------------------------------------------------------------
// CSV parsing (RFC 4180 style, tolerant)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct CsvRecord {
    fields: Vec<String>,
    /// Physical line number where this record starts (1-based, header line = 1).
    line: usize,
}

fn parse_csv_records(text: &str) -> Vec<CsvRecord> {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut records: Vec<CsvRecord> = Vec::new();
    let mut fields: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut at_field_start = true;
    let mut pending = false;
    let mut line = 1usize;
    let mut record_start_line = 1usize;
    let mut i = 0usize;

    while i < n {
        let c = chars[i];
        if in_quotes {
            if c == '"' {
                if i + 1 < n && chars[i + 1] == '"' {
                    field.push('"');
                    i += 2;
                } else {
                    in_quotes = false;
                    i += 1;
                }
            } else if c == '\r' || c == '\n' {
                if c == '\r' && i + 1 < n && chars[i + 1] == '\n' {
                    field.push('\r');
                    field.push('\n');
                    i += 2;
                } else {
                    field.push(c);
                    i += 1;
                }
                line += 1;
            } else {
                field.push(c);
                i += 1;
            }
            continue;
        }
        match c {
            '"' if at_field_start => {
                in_quotes = true;
                at_field_start = false;
                pending = true;
                i += 1;
            }
            ',' => {
                fields.push(std::mem::take(&mut field));
                at_field_start = true;
                pending = true;
                i += 1;
            }
            '\r' | '\n' => {
                let end = if c == '\r' && i + 1 < n && chars[i + 1] == '\n' {
                    i + 2
                } else {
                    i + 1
                };
                fields.push(std::mem::take(&mut field));
                records.push(CsvRecord {
                    fields: std::mem::take(&mut fields),
                    line: record_start_line,
                });
                line += 1;
                record_start_line = line;
                at_field_start = true;
                pending = false;
                i = end;
            }
            _ => {
                field.push(c);
                at_field_start = false;
                pending = true;
                i += 1;
            }
        }
    }
    if pending || !fields.is_empty() || !field.is_empty() {
        fields.push(field);
        records.push(CsvRecord {
            fields,
            line: record_start_line,
        });
    }
    records
}

fn csv_row_is_empty(rec: &CsvRecord) -> bool {
    rec.fields.iter().all(|f| f.trim().is_empty())
}

fn parse_csv_attachment(label: &str, text: &str, ctx: &mut Ctx) {
    let records = parse_csv_records(text);
    let Some(header_idx) = records.iter().position(|r| !csv_row_is_empty(r)) else {
        ctx.out
            .errors
            .push(format!("附件 {}：CSV 内容为空或没有表头", label));
        return;
    };
    let header = &records[header_idx];

    // Map header columns -> canonical targets. Unknown columns are ignored; duplicate
    // mapped columns are an error.
    let mut columns: Vec<(usize, KeyTarget)> = Vec::new();
    let mut seen: Vec<&'static str> = Vec::new();
    let mut has_lines = false;
    for (col, cell) in header.fields.iter().enumerate() {
        let target = resolve_key(cell, true);
        let id: &'static str = match target {
            KeyTarget::Unknown => continue,
            KeyTarget::Kind => "kind",
            KeyTarget::Tag => "tag",
            KeyTarget::Field(f) => f,
        };
        if target == KeyTarget::Field("lines") {
            has_lines = true;
        }
        if seen.contains(&id) {
            ctx.out
                .errors
                .push(format!("附件 {}：CSV 表头存在重复字段：{}", label, id));
            return;
        }
        seen.push(id);
        columns.push((col, target));
    }
    if has_lines {
        ctx.out.errors.push(format!(
            "附件 {}：CSV 不支持 lines 字段（期货明细请使用 JSON 附件）",
            label
        ));
        return;
    }
    if columns.is_empty() {
        ctx.out
            .errors
            .push(format!("附件 {}：CSV 表头没有可识别的字段", label));
        return;
    }

    let mut data_rows = 0usize;
    for rec in records.iter().skip(header_idx + 1) {
        if ctx.stop {
            break;
        }
        if csv_row_is_empty(rec) {
            continue;
        }
        data_rows += 1;
        let origin = format!("附件 {} 第 {} 行", label, rec.line);
        if data_rows > MAX_ROWS_PER_ATTACHMENT {
            ctx.out.errors.push(format!(
                "{}：数据行超过 {} 行上限，已停止解析",
                origin, MAX_ROWS_PER_ATTACHMENT
            ));
            break;
        }

        let mut row = RowData::default();
        let mut row_err: Option<String> = None;
        for (col, target) in &columns {
            let cell = rec
                .fields
                .get(*col)
                .map(String::as_str)
                .unwrap_or("")
                .trim();
            if cell.is_empty() {
                // Empty cell: does not override subject/defaults.
                continue;
            }
            match target {
                KeyTarget::Kind => match canonical_kind(cell) {
                    Some(k) => row.kind = Some(k.to_string()),
                    None => {
                        row_err = Some(format!("未知的记录类型：{}", clip(cell, 40)));
                        break;
                    }
                },
                KeyTarget::Tag => row.tag = Some(cell.to_string()),
                KeyTarget::Field(f) => {
                    row.fields.insert((*f).to_string(), cell.to_string());
                }
                KeyTarget::Unknown => {}
            }
        }
        if let Some(err) = row_err {
            ctx.out.errors.push(format!("{}：{}", origin, err));
            continue;
        }
        if !ctx.emit_record(&origin, None, Some(&row)) {
            break;
        }
    }

    if data_rows == 0 {
        ctx.out
            .errors
            .push(format!("附件 {}：CSV 没有数据行", label));
    }
}

// ---------------------------------------------------------------------------
// JSON parsing
// ---------------------------------------------------------------------------

/// Convert a JSON scalar to a string. Numbers use `Number::to_string()` (no f64
/// round-trip); `null` means "unset"; objects/arrays are errors (except for `lines`).
fn json_scalar(value: &Value, field: &str) -> Result<Option<String>, String> {
    match value {
        Value::Null => Ok(None),
        Value::String(s) => Ok(Some(s.clone())),
        Value::Number(n) => Ok(Some(n.to_string())),
        Value::Bool(b) => Ok(Some(b.to_string())),
        Value::Array(_) => Err(format!("字段 {} 不能是数组", field)),
        Value::Object(_) => Err(format!("字段 {} 不能是对象", field)),
    }
}

/// Apply one `key: value` pair from a JSON object to a row/defaults accumulator.
fn apply_json_field(row: &mut RowData, raw_key: &str, value: &Value) -> Result<(), String> {
    match resolve_key(raw_key, true) {
        // Unknown keys are ignored (even when their value is an object/array).
        KeyTarget::Unknown => Ok(()),
        KeyTarget::Kind => {
            let Some(s) = json_scalar(value, "kind")? else {
                return Ok(());
            };
            let t = s.trim();
            if t.is_empty() {
                return Ok(());
            }
            match canonical_kind(t) {
                Some(k) => {
                    row.kind = Some(k.to_string());
                    Ok(())
                }
                None => Err(format!("未知的记录类型：{}", clip(t, 40))),
            }
        }
        KeyTarget::Tag => {
            let Some(s) = json_scalar(value, "tag")? else {
                return Ok(());
            };
            let t = s.trim();
            if !t.is_empty() {
                row.tag = Some(t.to_string());
            }
            Ok(())
        }
        KeyTarget::Field(f) => {
            if f == "lines" {
                match value {
                    Value::Null => Ok(()),
                    Value::Array(_) => {
                        // `lines` is passed to the mapper as a compact JSON string.
                        let s = value.to_string();
                        if !s.trim().is_empty() {
                            row.fields.insert("lines".to_string(), s);
                        }
                        Ok(())
                    }
                    Value::Object(_) => Err("字段 lines 必须是数组".to_string()),
                    _ => {
                        if let Some(s) = json_scalar(value, "lines")? {
                            let t = s.trim();
                            if !t.is_empty() {
                                row.fields.insert("lines".to_string(), t.to_string());
                            }
                        }
                        Ok(())
                    }
                }
            } else {
                match json_scalar(value, f)? {
                    Some(s) => {
                        let t = s.trim();
                        if !t.is_empty() {
                            row.fields.insert(f.to_string(), t.to_string());
                        }
                        Ok(())
                    }
                    None => Ok(()),
                }
            }
        }
    }
}

fn build_json_row(map: &Map<String, Value>) -> Result<RowData, String> {
    let mut row = RowData::default();
    for (k, v) in map {
        apply_json_field(&mut row, k, v)?;
    }
    Ok(row)
}

fn normalize_items_key(raw: &str) -> bool {
    normalize_key(raw) == "items"
}

fn parse_json_attachment(label: &str, text: &str, ctx: &mut Ctx) {
    if text.trim().is_empty() {
        ctx.out
            .errors
            .push(format!("附件 {}：JSON 内容为空", label));
        return;
    }
    let value: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => {
            ctx.out.errors.push(format!(
                "附件 {}：JSON 解析失败：{}",
                label,
                clip(&e.to_string(), 160)
            ));
            return;
        }
    };

    match value {
        Value::Array(items) => {
            if items.is_empty() {
                ctx.out
                    .errors
                    .push(format!("附件 {}：JSON 数组为空，没有可解析的记录", label));
                return;
            }
            parse_json_items(label, &items, None, ctx);
        }
        Value::Object(map) => {
            let items_key = map.keys().find(|k| normalize_items_key(k)).cloned();
            match items_key {
                Some(key) => {
                    let Some(items_val) = map.get(&key) else {
                        ctx.out
                            .errors
                            .push(format!("附件 {}：JSON 内部错误（缺少 items）", label));
                        return;
                    };
                    let Value::Array(items) = items_val else {
                        ctx.out
                            .errors
                            .push(format!("附件 {}：items 字段必须是数组", label));
                        return;
                    };
                    if items.is_empty() {
                        ctx.out
                            .errors
                            .push(format!("附件 {}：items 为空，没有可解析的记录", label));
                        return;
                    }
                    // Top-level fields (except `items`) are defaults for every element.
                    let mut defaults = RowData::default();
                    for (k, v) in &map {
                        if k == &key || normalize_items_key(k) {
                            continue;
                        }
                        if let Err(e) = apply_json_field(&mut defaults, k, v) {
                            ctx.out.errors.push(format!("附件 {}：{}", label, e));
                            return;
                        }
                    }
                    parse_json_items(label, items, Some(&defaults), ctx);
                }
                None => {
                    // Single object: one row, no defaults.
                    let origin = format!("附件 {} 第 1 条", label);
                    match build_json_row(&map) {
                        Ok(row) => {
                            ctx.emit_record(&origin, None, Some(&row));
                        }
                        Err(e) => ctx.out.errors.push(format!("{}：{}", origin, e)),
                    }
                }
            }
        }
        _ => {
            ctx.out
                .errors
                .push(format!("附件 {}：JSON 顶层应为数组或对象", label));
        }
    }
}

fn parse_json_items(label: &str, items: &[Value], defaults: Option<&RowData>, ctx: &mut Ctx) {
    for (idx, item) in items.iter().enumerate() {
        if ctx.stop {
            break;
        }
        let origin = format!("附件 {} 第 {} 条", label, idx + 1);
        if idx + 1 > MAX_ROWS_PER_ATTACHMENT {
            ctx.out.errors.push(format!(
                "{}：数据行超过 {} 行上限，已停止解析",
                origin, MAX_ROWS_PER_ATTACHMENT
            ));
            break;
        }
        let Some(obj) = item.as_object() else {
            ctx.out
                .errors
                .push(format!("{}：应为 JSON 对象，已跳过", origin));
            continue;
        };
        match build_json_row(obj) {
            Ok(row) => {
                if !ctx.emit_record(&origin, defaults, Some(&row)) {
                    break;
                }
            }
            Err(e) => ctx.out.errors.push(format!("{}：{}", origin, e)),
        }
    }
}

// ---------------------------------------------------------------------------
// Public payload entry point
// ---------------------------------------------------------------------------

/// Parse a full message payload (data attachments preferred; otherwise plain-text body;
/// otherwise a subject-only record when the subject itself contains an amount/total/deposit).
pub fn parse_payload(
    subject: &SubjectInfo,
    sent_date: &str,
    body: Option<&str>,
    attachments: &[MailAttachment],
) -> ParsedRecords {
    let mut ctx = Ctx::new(subject, sent_date);

    // 1. Data attachments: if any exist, only attachments are parsed (body is ignored,
    //    even when every attachment fails or is empty).
    let data_atts: Vec<&MailAttachment> = attachments
        .iter()
        .filter(|a| data_attachment_kind(a).is_some())
        .collect();
    if !data_atts.is_empty() {
        let mut processed = 0usize;
        for att in data_atts {
            if ctx.stop {
                break;
            }
            let label = attachment_label(att);
            if processed >= MAX_DATA_ATTACHMENTS {
                ctx.out.errors.push(format!(
                    "附件 {}：数据附件数量超过 {} 个上限，已忽略该附件",
                    label, MAX_DATA_ATTACHMENTS
                ));
                continue;
            }
            processed += 1;
            let Some(kind) = data_attachment_kind(att) else {
                continue;
            };
            if att.data.len() > MAX_ATTACHMENT_BYTES {
                ctx.out.errors.push(format!(
                    "附件 {}：文件大小超过 1 MiB 上限，已跳过该附件",
                    label
                ));
                continue;
            }
            let decoded = decode_text(&att.data, att.charset.as_deref());
            let text = decoded.strip_prefix('\u{feff}').unwrap_or(&decoded);
            match kind {
                DataKind::Csv => parse_csv_attachment(&label, text, &mut ctx),
                DataKind::Json => parse_json_attachment(&label, text, &mut ctx),
            }
        }
        return ctx.out;
    }

    // 2. Plain-text body.
    if let Some(body_text) = body {
        parse_body_text(&mut ctx, body_text);
        if !ctx.out.records.is_empty() || !ctx.out.errors.is_empty() {
            return ctx.out;
        }
    }

    // 3. Subject-only fallback.
    let has_amount = ["amount", "total", "deposit"].iter().any(|k| {
        ctx.base
            .fields
            .get(*k)
            .is_some_and(|v| !v.trim().is_empty())
    });
    if has_amount {
        ctx.emit_record("主题", None, None);
    } else {
        ctx.out.errors.push(
            "没有识别到记录：正文为空或没有有效金额行，附件中没有 CSV/JSON 数据，主题也未包含 amount/total/deposit 字段"
                .to_string(),
        );
    }
    ctx.out
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mail::mime::MailAttachment;

    fn subj(raw: &str) -> SubjectInfo {
        parse_subject(raw).unwrap_or_else(|e| panic!("fixture subject should parse: {e}"))
    }

    fn spot_subject() -> SubjectInfo {
        subj("[BF1] spot | date=2026-12-22 | account=日常卡 | pool=recurring | tag=未分类")
    }

    fn att(name: &str, mime: &str, data: &str) -> MailAttachment {
        MailAttachment {
            file_name: name.to_string(),
            mime: mime.to_string(),
            charset: None,
            data: data.as_bytes().to_vec(),
        }
    }

    fn att_raw(name: &str, mime: &str, charset: Option<&str>, data: Vec<u8>) -> MailAttachment {
        MailAttachment {
            file_name: name.to_string(),
            mime: mime.to_string(),
            charset: charset.map(str::to_string),
            data,
        }
    }

    fn f<'a>(rec: &'a RawRecord, key: &str) -> Option<&'a str> {
        rec.fields.get(key).map(String::as_str)
    }

    // ----- subject -----

    #[test]
    fn subject_basic_and_field_extraction() {
        let info = subj(
            "[BF1] spot | date=2026-12-22 | account=日常卡 | pool=recurring | tag=未分类 | amount=35 | title=午饭",
        );
        assert_eq!(info.token, None);
        assert_eq!(info.kind, "spot");
        assert_eq!(info.tag.as_deref(), Some("未分类"));
        assert_eq!(
            info.fields.get("date").map(String::as_str),
            Some("2026-12-22")
        );
        assert_eq!(
            info.fields.get("account").map(String::as_str),
            Some("日常卡")
        );
        assert_eq!(
            info.fields.get("pool").map(String::as_str),
            Some("recurring")
        );
        assert_eq!(info.fields.get("amount").map(String::as_str), Some("35"));
        assert_eq!(info.fields.get("title").map(String::as_str), Some("午饭"));
        // tag is stored separately, never duplicated into fields; kind is positional.
        assert!(!info.fields.contains_key("tag"));
        assert!(!info.fields.contains_key("kind"));
    }

    #[test]
    fn subject_reply_prefixes() {
        for prefix in [
            "Re: ",
            "RE: ",
            "re: ",
            "回复: ",
            "回复：",
            "答复: ",
            "答复：",
        ] {
            let raw = format!("{prefix}[BF1] spot | amount=1");
            let info = subj(&raw);
            assert_eq!(info.kind, "spot", "{raw}");
            assert_eq!(info.fields.get("amount").map(String::as_str), Some("1"));
        }
        // Repeated (nested) prefixes are stripped.
        let info = subj("Re: RE: 回复: [BF1] income | amount=2");
        assert_eq!(info.kind, "income");
        // Fwd: / 转发: are NOT stripped.
        assert!(parse_subject("Fwd: [BF1] spot | amount=1").is_err());
        assert!(parse_subject("转发: [BF1] spot | amount=1").is_err());
        assert!(parse_subject("Re: Fwd: [BF1] spot | amount=1").is_err());
        // Missing marker entirely.
        assert!(parse_subject("spot | amount=1").is_err());
        assert!(parse_subject("hello [BF1] spot").is_err());
        assert!(parse_subject("Re: hello").is_err());
        assert!(parse_subject("[BF2] spot").is_err());
        assert!(parse_subject("").is_err());
    }

    #[test]
    fn subject_token_and_marker_boundaries() {
        let info = subj(
            "[BF1:my-token] income | account=日常卡 | amount=800 | incomeKind=oneoff | title=报销",
        );
        assert_eq!(info.token.as_deref(), Some("my-token"));
        assert_eq!(info.kind, "income");
        assert_eq!(
            info.fields.get("incomeKind").map(String::as_str),
            Some("oneoff")
        );

        // BF1 marker is case-insensitive; token is only trimmed, not lowercased/changed.
        assert_eq!(subj("[bf1] Spot").kind, "spot");
        let info = subj("[BF1:AbC-123] spot");
        assert_eq!(info.token.as_deref(), Some("AbC-123"));
        let info = subj("[BF1:  spaced token  ] spot");
        assert_eq!(info.token.as_deref(), Some("spaced token"));

        // `|` may follow the marker directly or after spaces.
        assert_eq!(
            subj("[BF1]|spot|amount=1")
                .fields
                .get("amount")
                .map(String::as_str),
            Some("1")
        );
        assert_eq!(
            subj("[BF1] | spot | amount=1")
                .fields
                .get("amount")
                .map(String::as_str),
            Some("1")
        );
        // `spot` may be followed directly by `|`.
        assert_eq!(
            subj("[BF1] spot|amount=1")
                .fields
                .get("amount")
                .map(String::as_str),
            Some("1")
        );

        // No fields at all is fine.
        let info = subj("[BF1] spot");
        assert!(info.fields.is_empty());
        assert_eq!(info.tag, None);

        // Marker must be followed by whitespace, `|` or end.
        assert!(parse_subject("[BF1]spot").is_err());
        assert!(parse_subject("[BF1]x").is_err());
        // Empty token is a subject error.
        assert!(parse_subject("[BF1:] spot").is_err());
        assert!(parse_subject("[BF1:   ] spot").is_err());
        // Malformed markers.
        assert!(parse_subject("[BF1").is_err());
        assert!(parse_subject("[BF1 extra] spot").is_err());
        assert!(parse_subject("[BF1] ").is_err());
        assert!(parse_subject("[]").is_err());
    }

    #[test]
    fn subject_kind_aliases() {
        let cases = [
            ("spot", "spot"),
            ("现货", "spot"),
            ("消费", "spot"),
            ("支出", "spot"),
            ("SPOT", "spot"),
            ("accrual", "accrual"),
            ("计提", "accrual"),
            ("transfer", "transfer"),
            ("转账", "transfer"),
            ("income", "income"),
            ("收入", "income"),
            ("opening", "opening"),
            ("期初", "opening"),
            ("realize", "realize"),
            ("兑现", "realize"),
            ("futures", "futures"),
            ("期货", "futures"),
        ];
        for (raw, expected) in cases {
            let info = subj(&format!("[BF1] {raw} | account=日常卡"));
            assert_eq!(info.kind, expected, "kind alias {raw}");
        }
        // Unknown kind is a subject error.
        let err = parse_subject("[BF1] bogus | amount=1").unwrap_err();
        assert!(err.contains("未知类型"), "{err}");
        assert!(parse_subject("[BF1] 不存在 | amount=1").is_err());
    }

    #[test]
    fn subject_quoted_values_and_escapes() {
        let info = subj("[BF1] spot | account=日常卡 | amount=20 | title=\"和同事 | 楼下\"");
        assert_eq!(
            info.fields.get("title").map(String::as_str),
            Some("和同事 | 楼下")
        );

        let info = subj("[BF1] spot | amount=20 | title='a|b' | note=\"a | b | c\"");
        assert_eq!(info.fields.get("title").map(String::as_str), Some("a|b"));
        assert_eq!(
            info.fields.get("note").map(String::as_str),
            Some("a | b | c")
        );

        let info = subj(r#"[BF1] spot | amount=1 | note="say \"hi\" | \\ done""#);
        assert_eq!(
            info.fields.get("note").map(String::as_str),
            Some("say \"hi\" | \\ done")
        );

        let info = subj("[BF1] spot | amount=1 | title=Bob's lunch");
        assert_eq!(
            info.fields.get("title").map(String::as_str),
            Some("Bob's lunch")
        );

        // Whitespace around keys/values is trimmed; inner spaces kept.
        let info = subj("[BF1] spot |  amount = 35  |  title =  午饭  加辣  ");
        assert_eq!(info.fields.get("amount").map(String::as_str), Some("35"));
        assert_eq!(
            info.fields.get("title").map(String::as_str),
            Some("午饭  加辣")
        );

        // A quote only counts when it wraps the whole value.
        let info = subj("[BF1] spot | amount=1 | title=\"a\" trailing");
        assert_eq!(
            info.fields.get("title").map(String::as_str),
            Some("\"a\" trailing")
        );

        // An unquoted value containing `|` splits into another segment which lacks `=`.
        assert!(parse_subject("[BF1] spot | amount=1 | title=a|b").is_err());
        // Unclosed quote: kept literally, no panic.
        let info = subj("[BF1] spot | amount=1 | title='unclosed");
        assert_eq!(
            info.fields.get("title").map(String::as_str),
            Some("'unclosed")
        );
        // Empty quoted / unquoted values are treated as unset.
        let info = subj("[BF1] spot | amount=1 | title=\"\" | note= ");
        assert!(!info.fields.contains_key("title"));
        assert!(!info.fields.contains_key("note"));
        // `note= ` (trailing spaces) also yields an empty value, not an error.
    }

    #[test]
    fn subject_accepts_reminder_style_quoted_values() {
        // Same shape the reminder sender produces (see reminder::quote_subject_value).
        let info = subj(
            "[BF1:tok_1] spot | date=2026-12-22 | account=日常卡 | pool=recurring | tag=\"餐 | 饮\"",
        );
        assert_eq!(info.token.as_deref(), Some("tok_1"));
        assert_eq!(info.kind, "spot");
        assert_eq!(info.tag.as_deref(), Some("餐 | 饮"));
        assert_eq!(
            info.fields.get("account").map(String::as_str),
            Some("日常卡")
        );

        let info = subj(r#"[BF1] spot | account="A \"B\" \\ C" | amount=1"#);
        assert_eq!(
            info.fields.get("account").map(String::as_str),
            Some("A \"B\" \\ C")
        );
    }

    #[test]
    fn subject_chinese_keys_and_aliases() {
        let info = subj(
            "[BF1] spot | 金额=35 | 日期=2026-12-22 | 项目=午饭 | 消费理由=吃饭 | 市场均价=40 | 预算归属月=2026-12 | 临时tag=餐饮 | 账户=日常卡 | 预算池=recurring | 临时标签=标签2",
        );
        assert_eq!(info.fields.get("amount").map(String::as_str), Some("35"));
        assert_eq!(
            info.fields.get("date").map(String::as_str),
            Some("2026-12-22")
        );
        assert_eq!(info.fields.get("title").map(String::as_str), Some("午饭"));
        assert_eq!(info.fields.get("reason").map(String::as_str), Some("吃饭"));
        assert_eq!(
            info.fields.get("marketPrice").map(String::as_str),
            Some("40")
        );
        assert_eq!(
            info.fields.get("budgetMonth").map(String::as_str),
            Some("2026-12")
        );
        assert_eq!(
            info.fields.get("account").map(String::as_str),
            Some("日常卡")
        );
        assert_eq!(
            info.fields.get("pool").map(String::as_str),
            Some("recurring")
        );
        // Duplicate `tag` aliases: last one wins.
        assert_eq!(info.tag.as_deref(), Some("标签2"));

        let info = subj(
            "[BF1] accrual | accrualDate=2026-12-01 | 理由=原因1 | 时效性=高 | 预期使用效果=好 | 使用时长=12 | 采购必要性=必要 | 预期目的=自用 | 预算归属月=2026-12 | 锁定月份=2027-01",
        );
        assert_eq!(info.kind, "accrual");
        assert_eq!(
            info.fields.get("date").map(String::as_str),
            Some("2026-12-01")
        );
        assert_eq!(info.fields.get("reason").map(String::as_str), Some("原因1"));
        assert_eq!(info.fields.get("urgency").map(String::as_str), Some("高"));
        assert_eq!(
            info.fields.get("expectedEffect").map(String::as_str),
            Some("好")
        );
        assert_eq!(
            info.fields.get("usageMonths").map(String::as_str),
            Some("12")
        );
        assert_eq!(
            info.fields.get("necessity").map(String::as_str),
            Some("必要")
        );
        assert_eq!(info.fields.get("purpose").map(String::as_str), Some("自用"));
        // budgetMonth aliases collide; the last one wins.
        assert_eq!(
            info.fields.get("budgetMonth").map(String::as_str),
            Some("2027-01")
        );

        let info = subj(
            "[BF1] transfer | 转出账户=日常卡 | 转出预算池=recurring | 转入账户=储备卡 | 转入预算池=oneoff | 金额=500 | 备注=储蓄",
        );
        assert_eq!(
            info.fields.get("fromAccount").map(String::as_str),
            Some("日常卡")
        );
        assert_eq!(
            info.fields.get("fromPool").map(String::as_str),
            Some("recurring")
        );
        assert_eq!(
            info.fields.get("toAccount").map(String::as_str),
            Some("储备卡")
        );
        assert_eq!(
            info.fields.get("toPool").map(String::as_str),
            Some("oneoff")
        );
        assert_eq!(info.fields.get("note").map(String::as_str), Some("储蓄"));

        let info = subj(
            "[BF1] futures | 供应商=某店 | 原币种=USD | 汇率=7.1 | 原币金额=70 | 截单日=2026-12-31 | 尾款账户=日常卡 | 尾款预算池=oneoff | 尾款月=2027-01 | 定金=100 | 订单总额=500 | 明细=[] | 总额=600",
        );
        assert_eq!(
            info.fields.get("vendorName").map(String::as_str),
            Some("某店")
        );
        assert_eq!(info.fields.get("currency").map(String::as_str), Some("USD"));
        assert_eq!(info.fields.get("fxRate").map(String::as_str), Some("7.1"));
        assert_eq!(
            info.fields.get("originalTotal").map(String::as_str),
            Some("70")
        );
        assert_eq!(
            info.fields.get("orderDeadline").map(String::as_str),
            Some("2026-12-31")
        );
        assert_eq!(
            info.fields.get("balanceAccount").map(String::as_str),
            Some("日常卡")
        );
        assert_eq!(
            info.fields.get("balancePool").map(String::as_str),
            Some("oneoff")
        );
        assert_eq!(
            info.fields.get("balanceMonth").map(String::as_str),
            Some("2027-01")
        );
        assert_eq!(info.fields.get("deposit").map(String::as_str), Some("100"));
        assert_eq!(info.fields.get("lines").map(String::as_str), Some("[]"));
        // `订单总额` then `总额`: last wins.
        assert_eq!(info.fields.get("total").map(String::as_str), Some("600"));

        // snake_case and camelCase variants both work.
        let info = subj("[BF1] income | income_kind=oneoff | from_account=A | to_account=B | market_price=9 | expected_effect=ok | usage_months=3 | balance_account=X | balance_pool=oneoff | balance_month=2027-01 | original_total=1 | order_deadline=2026-12-31 | vendor_name=V | fx_rate=1 | budget_month=2026-12");
        for key in [
            "incomeKind",
            "fromAccount",
            "toAccount",
            "marketPrice",
            "expectedEffect",
            "usageMonths",
            "balanceAccount",
            "balancePool",
            "balanceMonth",
            "originalTotal",
            "orderDeadline",
            "vendorName",
            "fxRate",
            "budgetMonth",
        ] {
            assert!(
                info.fields.contains_key(key),
                "missing alias mapping for {key}"
            );
        }
        let info = subj("[BF1] realize | 预算月=2026-12 | 月份=2027-01 | 账户=日常卡");
        assert_eq!(
            info.fields.get("month").map(String::as_str),
            Some("2027-01")
        );
    }

    #[test]
    fn subject_unknown_and_duplicate_keys() {
        let err = parse_subject("[BF1] spot | foo=bar").unwrap_err();
        assert!(err.contains("主题包含未知字段：foo"), "{err}");
        // `kind` is not a subject key (it is positional).
        let err = parse_subject("[BF1] spot | kind=spot").unwrap_err();
        assert!(err.contains("主题包含未知字段：kind"), "{err}");
        let err = parse_subject("[BF1] spot | 未知字段=1").unwrap_err();
        assert!(err.contains("主题包含未知字段：未知字段"), "{err}");
        // Missing `=`.
        assert!(parse_subject("[BF1] spot | foo").is_err());
        assert!(parse_subject("[BF1] spot | =1").is_err());
        // Duplicate values: last wins; empty value removes a previous one.
        let info = subj("[BF1] spot | amount=1 | amount=2 | title=第一 | title=第二");
        assert_eq!(info.fields.get("amount").map(String::as_str), Some("2"));
        assert_eq!(info.fields.get("title").map(String::as_str), Some("第二"));
        let info = subj("[BF1] spot | amount=1 | amount= | tag=餐饮 | tag=");
        assert!(!info.fields.contains_key("amount"));
        assert_eq!(info.tag, None);
        // No panic on hostile/odd inputs.
        for bad in [
            "[",
            "[BF1",
            "[BF1]",
            "[BF1] ",
            "[BF1] |",
            "[BF1] ||",
            "[BF1] spot |",
            "[BF1] spot | | |",
            "[BF1] spot | =",
            "[BF1] spot | ==x",
            "[BF1] spot | \"",
            "[BF1] spot | title=\"",
            "[BF1] spot | title='",
            "[BF1] spot | a",
            "[BF1] spot | kind=",
            "[BF1] spot | 金额",
            ": [BF1] spot",
            "[BF1] spot | amount=1 || title=x",
            "[BF1] spot | title=x | ",
        ] {
            let _ = parse_subject(bad);
        }
        // `|` empty segments are tolerated.
        let info = subj("[BF1] spot | amount=1 || title=x | ");
        assert_eq!(info.fields.get("amount").map(String::as_str), Some("1"));
        assert_eq!(info.fields.get("title").map(String::as_str), Some("x"));
    }

    // ----- body -----

    #[test]
    fn body_multi_line_and_merges_subject() {
        let s = spot_subject();
        let out = parse_payload(
            &s,
            "2026-12-22",
            Some("35 午饭\n18 咖啡 | 便利店\n128 外套\n"),
            &[],
        );
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert_eq!(out.records.len(), 3);

        let r0 = &out.records[0];
        assert_eq!(r0.origin, "正文第 1 行");
        assert_eq!(r0.kind.as_deref(), Some("spot"));
        assert_eq!(r0.tag.as_deref(), Some("未分类"));
        assert_eq!(f(r0, "amount"), Some("35"));
        assert_eq!(f(r0, "title"), Some("午饭"));
        assert_eq!(f(r0, "note"), None);
        assert_eq!(f(r0, "date"), Some("2026-12-22"));
        assert_eq!(f(r0, "account"), Some("日常卡"));
        assert_eq!(f(r0, "pool"), Some("recurring"));

        let r1 = &out.records[1];
        assert_eq!(r1.origin, "正文第 2 行");
        assert_eq!(f(r1, "amount"), Some("18"));
        assert_eq!(f(r1, "title"), Some("咖啡"));
        assert_eq!(f(r1, "note"), Some("便利店"));

        let r2 = &out.records[2];
        assert_eq!(r2.origin, "正文第 3 行");
        assert_eq!(f(r2, "amount"), Some("128"));
        assert_eq!(f(r2, "title"), Some("外套"));
        assert_eq!(f(r2, "note"), None);
    }

    #[test]
    fn body_pipe_formats() {
        let s = spot_subject();
        let body = [
            "35 | 午饭 | 便利店",
            "36 午饭2 | 备注2",
            "37 | 午饭3 | a | b",
            "38 午饭4 | a | b",
            "39 | 午饭5",
            "40 |",
            "41",
            "42 | 午饭8 | a |",
        ]
        .join("\n");
        let out = parse_payload(&s, "2026-12-22", Some(&body), &[]);
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert_eq!(out.records.len(), 8);

        let exp: [(&str, Option<&str>, Option<&str>); 8] = [
            ("35", Some("午饭"), Some("便利店")),
            ("36", Some("午饭2"), Some("备注2")),
            ("37", Some("午饭3"), Some("a | b")),
            ("38", Some("午饭4"), Some("a | b")),
            ("39", Some("午饭5"), None),
            ("40", None, None),
            ("41", None, None),
            ("42", Some("午饭8"), Some("a")),
        ];
        for (i, (amount, title, note)) in exp.iter().enumerate() {
            let rec = &out.records[i];
            assert_eq!(f(rec, "amount"), Some(*amount), "row {i} amount");
            assert_eq!(f(rec, "title"), *title, "row {i} title");
            assert_eq!(f(rec, "note"), *note, "row {i} note");
            assert_eq!(rec.origin, format!("正文第 {} 行", i + 1));
        }
        // Title with internal spaces in the "金额 标题 | 备注" form.
        let out = parse_payload(&s, "2026-12-22", Some("35 午饭 加辣 | 备注"), &[]);
        assert_eq!(out.records.len(), 1);
        assert_eq!(f(&out.records[0], "title"), Some("午饭 加辣"));
        assert_eq!(f(&out.records[0], "note"), Some("备注"));
    }

    #[test]
    fn body_amount_rules() {
        let s = spot_subject();
        let body = "¥1,280.00 外套\n￥35.5 咖啡\n1,234 家电\n1,234,567.89 大件\n0.5 糖\n+5 奖励\n¥ 1,280.00 外套2\n￥ 35 | 午餐\n";
        let out = parse_payload(&s, "2026-12-22", Some(body), &[]);
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert_eq!(out.records.len(), 8);
        let amounts: Vec<Option<&str>> = out.records.iter().map(|r| f(r, "amount")).collect();
        assert_eq!(
            amounts,
            vec![
                Some("¥1,280.00"),
                Some("￥35.5"),
                Some("1,234"),
                Some("1,234,567.89"),
                Some("0.5"),
                Some("+5"),
                Some("¥ 1,280.00"),
                Some("￥ 35")
            ]
        );
        assert_eq!(f(&out.records[0], "title"), Some("外套"));
        assert_eq!(f(&out.records[1], "title"), Some("咖啡"));
        assert_eq!(f(&out.records[6], "title"), Some("外套2"));
        assert_eq!(f(&out.records[7], "title"), None);
        assert_eq!(f(&out.records[7], "note"), Some("午餐"));

        let bad_lines = [
            "0 零",
            "0.00 零",
            "-5 负数",
            "¥0 零",
            "¥-1 负",
            "1,23 坏",
            "12,34.5 坏",
            "1,2345 坏",
            "1.2.3 坏",
            "35. 坏",
            ".5 点五",
            "午饭 35",
        ];
        let body = bad_lines.join("\n");
        let out = parse_payload(&s, "2026-12-22", Some(&body), &[]);
        assert!(out.records.is_empty());
        assert_eq!(out.errors.len(), bad_lines.len(), "{:?}", out.errors);
        for (i, err) in out.errors.iter().enumerate() {
            assert!(
                err.starts_with(&format!("正文第 {} 行：金额", i + 1)),
                "error {i}: {err}"
            );
        }
        assert!(out.errors[11].contains("金额“午饭”"));
        assert!(out.errors[0].contains("金额“0”"));
    }

    #[test]
    fn body_ignores_chatter_and_stops_at_quotes() {
        let s = spot_subject();
        let body = "谢谢\n今天天气不错\n\n35 午饭\n签名档\n";
        let out = parse_payload(&s, "2026-12-22", Some(body), &[]);
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert_eq!(out.records.len(), 1);
        assert_eq!(out.records[0].origin, "正文第 4 行");

        let markers = [
            "> 引用 35",
            ">",
            "---",
            "---- 请把回复写在上方 ----",
            "___",
            "发件人: a@example.com",
            "发件人：a@example.com",
            "From: Alice <a@example.com>",
            "from: Alice <a@example.com>",
            "From：Alice <a@example.com>",
            "在 2025年7月1日，Alice 写道：",
            "在 2025年7月1日，Alice 寫道：",
            "On Tue, Jul 1, 2025 at 10:00 Alice <a@example.com> wrote:",
            "on Tue Jul 1 2025 Alice wrote：",
        ];
        for marker in markers {
            let body = format!("35 午饭\n{marker}\n40 被引用\n50 也被引用\n");
            let out = parse_payload(&s, "2026-12-22", Some(&body), &[]);
            assert!(out.errors.is_empty(), "marker {marker}: {:?}", out.errors);
            assert_eq!(out.records.len(), 1, "marker {marker}");
            assert_eq!(f(&out.records[0], "amount"), Some("35"), "marker {marker}");
            assert_eq!(out.records[0].origin, "正文第 1 行", "marker {marker}");
        }
    }

    #[test]
    fn body_first_line_quote_then_fallback_or_error() {
        // No subject amount: quoted-only body -> no records/errors -> "没有识别到记录".
        let s = spot_subject();
        let out = parse_payload(&s, "2026-12-22", Some("> 35 午饭\n> 18 咖啡\n"), &[]);
        assert!(out.records.is_empty());
        assert_eq!(out.errors.len(), 1);
        assert!(
            out.errors[0].starts_with("没有识别到记录"),
            "{:?}",
            out.errors
        );

        // Subject amount present: quoted-only body still allows subject-only fallback.
        let s = subj("[BF1] spot | date=2026-12-22 | account=日常卡 | amount=35 | title=午饭");
        let out = parse_payload(&s, "2026-12-22", Some("> 引用\n---\n"), &[]);
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert_eq!(out.records.len(), 1);
        assert_eq!(out.records[0].origin, "主题");
        assert_eq!(f(&out.records[0], "amount"), Some("35"));
    }

    #[test]
    fn body_errors_keep_other_rows_and_prevent_fallback() {
        let s = subj("[BF1] spot | date=2026-12-22 | account=日常卡 | amount=99 | title=主题标题");
        // Valid + invalid rows: both kept, no fallback.
        let out = parse_payload(&s, "2026-12-22", Some("午饭 35\n36 咖啡\n"), &[]);
        assert_eq!(out.records.len(), 1);
        assert_eq!(out.errors.len(), 1);
        assert!(
            out.errors[0].starts_with("正文第 1 行：金额"),
            "{:?}",
            out.errors
        );
        assert_eq!(f(&out.records[0], "amount"), Some("36"));
        assert_eq!(f(&out.records[0], "title"), Some("咖啡"));
        assert_eq!(out.records[0].origin, "正文第 2 行");

        // Only invalid rows: errors only, NO subject-only fallback even though subject has amount.
        let out = parse_payload(&s, "2026-12-22", Some("午饭 35\n0 零\n"), &[]);
        assert!(out.records.is_empty());
        assert_eq!(out.errors.len(), 2);

        // Body record overrides subject amount/title; only one record, no subject-only record.
        let out = parse_payload(&s, "2026-12-22", Some("36 咖啡\n"), &[]);
        assert_eq!(out.records.len(), 1);
        assert_eq!(f(&out.records[0], "amount"), Some("36"));
        assert_eq!(f(&out.records[0], "title"), Some("咖啡"));
    }

    #[test]
    fn body_origin_line_numbers_and_empty_title_inherits() {
        let s =
            subj("[BF1] spot | date=2026-12-22 | account=日常卡 | title=默认标题 | note=默认备注");
        let out = parse_payload(&s, "2026-12-22", Some("\n\n35 午饭\n\n午饭 99\n"), &[]);
        assert_eq!(out.records.len(), 1);
        assert_eq!(out.records[0].origin, "正文第 3 行");
        assert_eq!(out.errors.len(), 1);
        assert!(
            out.errors[0].starts_with("正文第 5 行：金额"),
            "{:?}",
            out.errors
        );

        // Empty title/note in the line do not override subject defaults.
        let out = parse_payload(&s, "2026-12-22", Some("35 | | 新备注\n36 新标题\n"), &[]);
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert_eq!(f(&out.records[0], "title"), Some("默认标题"));
        assert_eq!(f(&out.records[0], "note"), Some("新备注"));
        assert_eq!(f(&out.records[1], "title"), Some("新标题"));
        assert_eq!(f(&out.records[1], "note"), Some("默认备注"));
    }

    // ----- subject-only fallback -----

    #[test]
    fn subject_only_fallback() {
        let s = subj("[BF1] spot | date=2026-12-22 | account=日常卡 | pool=recurring | tag=餐饮 | amount=35 | title=午饭");
        for body in [
            None,
            Some(""),
            Some("   \n\n"),
            Some("谢谢\n今天天气不错\n"),
        ] {
            let out = parse_payload(&s, "2026-12-22", body, &[]);
            assert!(out.errors.is_empty(), "body {body:?}: {:?}", out.errors);
            assert_eq!(out.records.len(), 1, "body {body:?}");
            let r = &out.records[0];
            assert_eq!(r.origin, "主题");
            assert_eq!(r.kind.as_deref(), Some("spot"));
            assert_eq!(r.tag.as_deref(), Some("餐饮"));
            assert_eq!(f(r, "amount"), Some("35"));
            assert_eq!(f(r, "title"), Some("午饭"));
            assert_eq!(f(r, "date"), Some("2026-12-22"));
        }

        // `total` / `deposit` also trigger the fallback.
        let s = subj("[BF1] futures | date=2026-12-22 | account=日常卡 | title=手办 | deposit=100 | total=500");
        let out = parse_payload(&s, "2026-12-22", None, &[]);
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert_eq!(out.records.len(), 1);
        assert_eq!(out.records[0].kind.as_deref(), Some("futures"));
        assert_eq!(f(&out.records[0], "deposit"), Some("100"));
        assert_eq!(f(&out.records[0], "total"), Some("500"));

        // No amount/total/deposit -> "没有识别到记录".
        let s = spot_subject();
        let out = parse_payload(&s, "2026-12-22", None, &[]);
        assert!(out.records.is_empty());
        assert_eq!(out.errors.len(), 1);
        assert!(
            out.errors[0].starts_with("没有识别到记录"),
            "{:?}",
            out.errors
        );

        // Invalid date/amount strings are passed through (validated by map, not here).
        let s = subj("[BF1] spot | date=not-a-date | account=日常卡 | amount=abc");
        let out = parse_payload(&s, "2026-12-22", None, &[]);
        assert!(out.errors.is_empty());
        assert_eq!(out.records.len(), 1);
        assert_eq!(f(&out.records[0], "date"), Some("not-a-date"));
        assert_eq!(f(&out.records[0], "amount"), Some("abc"));
    }

    #[test]
    fn date_defaults_to_sent_date() {
        // Subject has no date; body row has none -> sent_date is inserted.
        let s = subj("[BF1] spot | account=日常卡 | pool=recurring");
        let out = parse_payload(&s, "2026-12-22", Some("35 午饭\n"), &[]);
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert_eq!(f(&out.records[0], "date"), Some("2026-12-22"));

        // Subject date wins over sent_date.
        let s = subj("[BF1] spot | date=2026-01-01 | account=日常卡 | pool=recurring");
        let out = parse_payload(&s, "2026-12-22", Some("35 午饭\n"), &[]);
        assert_eq!(f(&out.records[0], "date"), Some("2026-01-01"));

        // CSV row date overrides subject; empty row date inherits subject.
        let s = subj("[BF1] spot | date=2026-01-01 | account=日常卡 | pool=recurring");
        let csv = att("d.csv", "text/csv", "date,amount\n2026-02-02,1\n,2\n");
        let out = parse_payload(&s, "2026-12-22", None, &[csv]);
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert_eq!(out.records.len(), 2);
        assert_eq!(f(&out.records[0], "date"), Some("2026-02-02"));
        assert_eq!(f(&out.records[1], "date"), Some("2026-01-01"));
    }

    // ----- CSV -----

    #[test]
    fn csv_quotes_commas_newlines_and_chinese_headers() {
        let s = spot_subject();
        let csv =
            "金额,标题,备注,原因\n35,午饭,\"公司楼下, 二楼\",吃饭\n128,外套,\"第一行\n第二行\",\n";
        let out = parse_payload(
            &s,
            "2026-12-22",
            None,
            &[att("records.csv", "text/csv", csv)],
        );
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert_eq!(out.records.len(), 2);

        let r0 = &out.records[0];
        assert_eq!(r0.origin, "附件 records.csv 第 2 行");
        assert_eq!(r0.kind.as_deref(), Some("spot"));
        assert_eq!(r0.tag.as_deref(), Some("未分类"));
        assert_eq!(f(r0, "amount"), Some("35"));
        assert_eq!(f(r0, "title"), Some("午饭"));
        assert_eq!(f(r0, "note"), Some("公司楼下, 二楼"));
        assert_eq!(f(r0, "reason"), Some("吃饭"));
        assert_eq!(f(r0, "account"), Some("日常卡"));

        let r1 = &out.records[1];
        // The record starts on physical line 3; its note spans lines 3-4.
        assert_eq!(r1.origin, "附件 records.csv 第 3 行");
        assert_eq!(f(r1, "amount"), Some("128"));
        assert_eq!(f(r1, "title"), Some("外套"));
        assert_eq!(f(r1, "note"), Some("第一行\n第二行"));
        assert_eq!(f(r1, "reason"), None);

        // Doubled quotes -> literal quote; CRLF line endings.
        let csv = "amount,title,note\r\n35,\"说 \"\"你好\"\"\",\"a, b\"\r\n";
        let out = parse_payload(&s, "2026-12-22", None, &[att("q.csv", "text/csv", csv)]);
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert_eq!(out.records.len(), 1);
        assert_eq!(f(&out.records[0], "title"), Some("说 \"你好\""));
        assert_eq!(f(&out.records[0], "note"), Some("a, b"));
        assert_eq!(out.records[0].origin, "附件 q.csv 第 2 行");
    }

    #[test]
    fn csv_tag_column_and_chinese_alias() {
        let s = spot_subject();
        let csv = "金额,标题,备注,临时tag\n35,午饭,公司楼下,餐饮\n36,咖啡,,饮品\n";
        let out = parse_payload(&s, "2026-12-22", None, &[att("t.csv", "text/csv", csv)]);
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert_eq!(out.records.len(), 2);
        assert_eq!(out.records[0].tag.as_deref(), Some("餐饮"));
        assert_eq!(f(&out.records[0], "note"), Some("公司楼下"));
        assert_eq!(out.records[1].tag.as_deref(), Some("饮品"));
        assert_eq!(f(&out.records[1], "note"), None);
        // tag never appears in fields.
        assert!(!out.records[0].fields.contains_key("tag"));
    }

    #[test]
    fn csv_row_overrides_subject_and_empty_cells_inherit() {
        let s = subj(
            "[BF1] spot | date=2026-12-22 | account=日常卡 | pool=recurring | tag=未分类 | title=默认标题 | note=默认备注",
        );
        let csv = "date,amount,title,note,account\n2026-12-21,35,,,\n,18,咖啡,便利店,储备卡\n";
        let out = parse_payload(&s, "2026-12-22", None, &[att("r.csv", "text/csv", csv)]);
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert_eq!(out.records.len(), 2);

        let r0 = &out.records[0];
        assert_eq!(f(r0, "date"), Some("2026-12-21"));
        assert_eq!(f(r0, "amount"), Some("35"));
        assert_eq!(f(r0, "title"), Some("默认标题"));
        assert_eq!(f(r0, "note"), Some("默认备注"));
        assert_eq!(f(r0, "account"), Some("日常卡"));
        assert_eq!(r0.tag.as_deref(), Some("未分类"));
        assert_eq!(r0.origin, "附件 r.csv 第 2 行");

        let r1 = &out.records[1];
        assert_eq!(f(r1, "date"), Some("2026-12-22"));
        assert_eq!(f(r1, "amount"), Some("18"));
        assert_eq!(f(r1, "title"), Some("咖啡"));
        assert_eq!(f(r1, "note"), Some("便利店"));
        assert_eq!(f(r1, "account"), Some("储备卡"));
        assert_eq!(r1.origin, "附件 r.csv 第 3 行");
    }

    #[test]
    fn csv_kind_column_overrides_and_bad_kind_skips_only_that_row() {
        let s = spot_subject();
        let csv = "kind,amount,fromAccount,toAccount,note\nspot,35,,,午饭\ntransfer,500,日常卡,储备卡,月度储蓄\nbogus,10,,,\n,20,,,\n";
        let out = parse_payload(&s, "2026-12-22", None, &[att("mix.csv", "text/csv", csv)]);
        assert_eq!(out.records.len(), 3, "{:?}", out.errors);
        assert_eq!(out.errors.len(), 1);
        assert_eq!(out.errors[0], "附件 mix.csv 第 4 行：未知的记录类型：bogus");

        assert_eq!(out.records[0].kind.as_deref(), Some("spot"));
        assert_eq!(f(&out.records[0], "amount"), Some("35"));
        assert_eq!(f(&out.records[0], "note"), Some("午饭"));

        let tr = &out.records[1];
        assert_eq!(tr.kind.as_deref(), Some("transfer"));
        assert_eq!(f(tr, "fromAccount"), Some("日常卡"));
        assert_eq!(f(tr, "toAccount"), Some("储备卡"));
        assert_eq!(f(tr, "amount"), Some("500"));
        assert_eq!(f(tr, "note"), Some("月度储蓄"));

        assert_eq!(out.records[2].kind.as_deref(), Some("spot"));
        assert_eq!(f(&out.records[2], "amount"), Some("20"));
        assert_eq!(out.records[2].origin, "附件 mix.csv 第 5 行");
    }

    #[test]
    fn csv_and_json_kind_chinese_aliases() {
        let s = spot_subject();
        let out = parse_payload(
            &s,
            "2026-12-22",
            None,
            &[att(
                "k.csv",
                "text/csv",
                "kind,amount,note\n转账,500,储蓄\n计提,10,预估\n",
            )],
        );
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert_eq!(out.records.len(), 2);
        assert_eq!(out.records[0].kind.as_deref(), Some("transfer"));
        assert_eq!(out.records[1].kind.as_deref(), Some("accrual"));

        let out = parse_payload(
            &s,
            "2026-12-22",
            None,
            &[att(
                "k.json",
                "application/json",
                r#"[{"kind":"收入","amount":1},{"kind":"期货","amount":2},{"kind":"支出","amount":3}]"#,
            )],
        );
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        let kinds: Vec<Option<&str>> = out.records.iter().map(|r| r.kind.as_deref()).collect();
        assert_eq!(kinds, vec![Some("income"), Some("futures"), Some("spot")]);
    }

    #[test]
    fn csv_structural_errors() {
        let s = spot_subject();
        let cases: [(&str, &str); 7] = [
            ("", "CSV 内容为空"),
            ("   \n\n", "CSV 内容为空"),
            ("foo,bar\n1,2\n", "CSV 表头没有可识别的字段"),
            ("amount,title\n", "CSV 没有数据行"),
            ("amount,title\n\n\n", "CSV 没有数据行"),
            ("amount,金额\n1,2\n", "CSV 表头存在重复字段"),
            ("amount,lines\n1,[]\n", "CSV 不支持 lines 字段"),
        ];
        for (csv, expected) in cases {
            let out = parse_payload(&s, "2026-12-22", None, &[att("e.csv", "text/csv", csv)]);
            assert!(out.records.is_empty(), "csv {csv:?}: {:?}", out.records);
            assert_eq!(out.errors.len(), 1, "csv {csv:?}: {:?}", out.errors);
            assert!(
                out.errors[0].contains(expected),
                "csv {csv:?}: {} (expected {expected})",
                out.errors[0]
            );
            assert!(
                out.errors[0].contains("附件 e.csv"),
                "missing origin: {}",
                out.errors[0]
            );
        }

        // Unknown columns are ignored; all-empty data rows are skipped; blank lines before
        // the header are fine and line numbers stay physical.
        let csv = "\n\namount,title,unknown\n\n35,午饭,x\n,,\n36,咖啡,y\n";
        let out = parse_payload(&s, "2026-12-22", None, &[att("o.csv", "text/csv", csv)]);
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert_eq!(out.records.len(), 2);
        assert_eq!(out.records[0].origin, "附件 o.csv 第 5 行");
        assert_eq!(out.records[1].origin, "附件 o.csv 第 7 行");
        assert_eq!(f(&out.records[0], "title"), Some("午饭"));
        assert_eq!(f(&out.records[1], "title"), Some("咖啡"));
    }

    #[test]
    fn csv_bom_and_gbk_charset() {
        let s = spot_subject();
        // UTF-8 BOM.
        let mut data = b"\xEF\xBB\xBF".to_vec();
        data.extend_from_slice("amount,title\n35,午饭\n".as_bytes());
        let out = parse_payload(
            &s,
            "2026-12-22",
            None,
            &[att_raw("bom.csv", "text/csv", Some("utf-8"), data)],
        );
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert_eq!(out.records.len(), 1);
        assert_eq!(f(&out.records[0], "title"), Some("午饭"));

        // GBK: "金额,标题,备注\n35,午饭,公司楼下\n" (charset=gbk).
        #[cfg(windows)]
        {
            let gbk: Vec<u8> = vec![
                0xBD, 0xF0, 0xB6, 0xEE, 0x2C, 0xB1, 0xEA, 0xCC, 0xE2, 0x2C, 0xB1, 0xB8, 0xD7, 0xA2,
                0x0A, 0x33, 0x35, 0x2C, 0xCE, 0xE7, 0xB7, 0xB9, 0x2C, 0xB9, 0xAB, 0xCB, 0xBE, 0xC2,
                0xA5, 0xCF, 0xC2, 0x0A,
            ];
            let out = parse_payload(
                &s,
                "2026-12-22",
                None,
                &[att_raw("gbk.csv", "text/csv", Some("gbk"), gbk)],
            );
            assert!(out.errors.is_empty(), "{:?}", out.errors);
            assert_eq!(out.records.len(), 1);
            assert_eq!(f(&out.records[0], "amount"), Some("35"));
            assert_eq!(f(&out.records[0], "title"), Some("午饭"));
            assert_eq!(f(&out.records[0], "note"), Some("公司楼下"));
        }
    }

    #[test]
    fn data_attachment_identification_and_priority_over_body() {
        let s = spot_subject();
        // Non-data attachment is ignored; body is parsed.
        let out = parse_payload(
            &s,
            "2026-12-22",
            Some("35 午饭\n"),
            &[
                att("notes.txt", "text/plain", "not data"),
                att("photo.png", "image/png", "\u{0}PNG"),
            ],
        );
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert_eq!(out.records.len(), 1);
        assert_eq!(f(&out.records[0], "amount"), Some("35"));

        // Data attachment by MIME only (no filename) -> body ignored.
        let out = parse_payload(
            &s,
            "2026-12-22",
            Some("99 正文\n"),
            &[att("", "text/csv", "amount,title\n35,午饭\n")],
        );
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert_eq!(out.records.len(), 1);
        assert_eq!(f(&out.records[0], "amount"), Some("35"));
        assert_eq!(out.records[0].origin, "附件 未命名附件 第 2 行");

        // Data attachment by uppercase extension despite generic MIME.
        let out = parse_payload(
            &s,
            "2026-12-22",
            Some("99 正文\n"),
            &[att(
                "DATA.CSV",
                "application/octet-stream",
                "amount,title\n35,午饭\n",
            )],
        );
        assert_eq!(out.records.len(), 1);
        assert_eq!(f(&out.records[0], "amount"), Some("35"));

        // `.json` extension with generic MIME -> parsed as JSON.
        let out = parse_payload(
            &s,
            "2026-12-22",
            Some("99 正文\n"),
            &[att(
                "data.JSON",
                "application/octet-stream",
                r#"[{"amount":35}]"#,
            )],
        );
        assert_eq!(out.records.len(), 1);
        assert_eq!(f(&out.records[0], "amount"), Some("35"));

        // application/json MIME without filename.
        let out = parse_payload(
            &s,
            "2026-12-22",
            None,
            &[att(
                "",
                "application/json; charset=utf-8",
                r#"[{"amount":35}]"#,
            )],
        );
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert_eq!(out.records.len(), 1);

        // A failing data attachment does NOT fall back to the body.
        let out = parse_payload(
            &s,
            "2026-12-22",
            Some("35 正文\n"),
            &[att("empty.csv", "text/csv", "")],
        );
        assert!(out.records.is_empty());
        assert_eq!(out.errors.len(), 1);
        assert!(out.errors[0].contains("CSV 内容为空"), "{:?}", out.errors);
    }

    #[test]
    fn attachment_limits() {
        let s = spot_subject();

        // > 1 MiB: skipped with an error; other attachments still parsed; body ignored.
        let mut big = "amount,title\n".to_string();
        big.push_str(&"x".repeat(MAX_ATTACHMENT_BYTES));
        let good = att("good.csv", "text/csv", "amount,title\n35,午饭\n");
        let out = parse_payload(
            &s,
            "2026-12-22",
            Some("99 正文\n"),
            &[att("big.csv", "text/csv", &big), good],
        );
        assert_eq!(out.errors.len(), 1, "{:?}", out.errors);
        assert!(
            out.errors[0].contains("附件 big.csv") && out.errors[0].contains("1 MiB"),
            "{:?}",
            out.errors
        );
        assert_eq!(out.records.len(), 1);
        assert_eq!(f(&out.records[0], "amount"), Some("35"));

        // > 5 data attachments: first 5 processed, extras reported and ignored.
        let atts: Vec<MailAttachment> = (1..=6)
            .map(|i| att(&format!("a{i}.csv"), "text/csv", &format!("amount\n{i}\n")))
            .collect();
        let out = parse_payload(&s, "2026-12-22", None, &atts);
        assert_eq!(out.records.len(), 5);
        assert_eq!(out.errors.len(), 1, "{:?}", out.errors);
        assert!(
            out.errors[0].contains("附件 a6.csv") && out.errors[0].contains("超过 5 个"),
            "{:?}",
            out.errors
        );
        let amounts: Vec<Option<&str>> = out.records.iter().map(|r| f(r, "amount")).collect();
        assert_eq!(
            amounts,
            vec![Some("1"), Some("2"), Some("3"), Some("4"), Some("5")]
        );

        // > 500 rows in one attachment: first 500 kept, then error and stop.
        let mut csv = String::from("amount,title\n");
        for i in 1..=501 {
            csv.push_str(&format!("{i},t{i}\n"));
        }
        let out = parse_payload(&s, "2026-12-22", None, &[att("big.csv", "text/csv", &csv)]);
        assert_eq!(out.records.len(), 500);
        assert_eq!(out.errors.len(), 1, "{:?}", out.errors);
        assert_eq!(
            out.errors[0],
            "附件 big.csv 第 502 行：数据行超过 500 行上限，已停止解析"
        );
        assert_eq!(f(out.records.last().unwrap(), "amount"), Some("500"));

        // Total record cap: 400 + 400 + 400 -> 1000 kept, 1001st triggers error and stops.
        let mk = |name: &str, start: usize| {
            let mut csv = String::from("amount,title\n");
            for i in start..start + 400 {
                csv.push_str(&format!("{i},t{i}\n"));
            }
            att(name, "text/csv", &csv)
        };
        let out = parse_payload(
            &s,
            "2026-12-22",
            None,
            &[mk("a.csv", 1), mk("b.csv", 1001), mk("c.csv", 2001)],
        );
        assert_eq!(out.records.len(), MAX_TOTAL_RECORDS);
        assert_eq!(out.errors.len(), 1, "{:?}", out.errors);
        assert!(
            out.errors[0].contains("累计记录超过 1000 条上限")
                && out.errors[0].contains("附件 c.csv"),
            "{:?}",
            out.errors
        );
        // Third attachment contributes 200 records (1000 - 800), then row 201 is refused.
        assert!(
            out.errors[0].starts_with("附件 c.csv 第 202 行："),
            "{:?}",
            out.errors
        );
        assert_eq!(out.records.len(), 800 + 200);
    }

    // ----- JSON -----

    #[test]
    fn json_top_level_array() {
        let s = spot_subject();
        let json = r#"[{"amount":35,"title":"午饭","note":"公司楼下"},{"amount":"18.5","title":"咖啡"},{"amount":800,"title":"工资"}]"#;
        let out = parse_payload(
            &s,
            "2026-12-22",
            None,
            &[att("items.json", "application/json", json)],
        );
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert_eq!(out.records.len(), 3);

        let r0 = &out.records[0];
        assert_eq!(r0.origin, "附件 items.json 第 1 条");
        assert_eq!(r0.kind.as_deref(), Some("spot"));
        assert_eq!(r0.tag.as_deref(), Some("未分类"));
        assert_eq!(f(r0, "amount"), Some("35"));
        assert_eq!(f(r0, "title"), Some("午饭"));
        assert_eq!(f(r0, "note"), Some("公司楼下"));
        assert_eq!(f(r0, "date"), Some("2026-12-22"));
        assert_eq!(f(r0, "account"), Some("日常卡"));

        assert_eq!(out.records[1].origin, "附件 items.json 第 2 条");
        assert_eq!(f(&out.records[1], "amount"), Some("18.5"));
        assert_eq!(f(&out.records[1], "title"), Some("咖啡"));

        // Integer number keeps its text form (not converted through f64).
        assert_eq!(f(&out.records[2], "amount"), Some("800"));
        assert_eq!(out.records[2].origin, "附件 items.json 第 3 条");
    }

    #[test]
    fn json_items_with_defaults_and_precedence() {
        let s = spot_subject();
        let json = r#"{
            "kind": "spot",
            "date": "2026-01-02",
            "account": "默认账户",
            "pool": "oneoff",
            "tag": "默认tag",
            "title": "默认标题",
            "note": "默认备注",
            "items": [
                {"amount": 35, "title": "午饭"},
                {"amount": 18, "title": "咖啡", "note": "便利店", "tag": "行tag", "kind": "accrual", "account": "行账户"}
            ]
        }"#;
        let out = parse_payload(
            &s,
            "2026-12-22",
            None,
            &[att("d.json", "application/json", json)],
        );
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert_eq!(out.records.len(), 2);

        let r0 = &out.records[0];
        assert_eq!(r0.origin, "附件 d.json 第 1 条");
        assert_eq!(r0.kind.as_deref(), Some("spot"));
        assert_eq!(r0.tag.as_deref(), Some("默认tag"));
        assert_eq!(f(r0, "amount"), Some("35"));
        assert_eq!(f(r0, "title"), Some("午饭"));
        assert_eq!(f(r0, "note"), Some("默认备注"));
        assert_eq!(f(r0, "date"), Some("2026-01-02"));
        assert_eq!(f(r0, "account"), Some("默认账户"));
        assert_eq!(f(r0, "pool"), Some("oneoff"));

        let r1 = &out.records[1];
        assert_eq!(r1.origin, "附件 d.json 第 2 条");
        assert_eq!(r1.kind.as_deref(), Some("accrual"));
        assert_eq!(r1.tag.as_deref(), Some("行tag"));
        assert_eq!(f(r1, "amount"), Some("18"));
        assert_eq!(f(r1, "title"), Some("咖啡"));
        assert_eq!(f(r1, "note"), Some("便利店"));
        assert_eq!(f(r1, "account"), Some("行账户"));
        assert_eq!(f(r1, "date"), Some("2026-01-02"));
        assert_eq!(f(r1, "pool"), Some("oneoff"));
    }

    #[test]
    fn json_single_object_with_lines() {
        let s = subj("[BF1] futures | date=2026-12-22 | account=日常卡 | pool=oneoff | tag=未分类");
        let json = r#"{
            "title": "手办",
            "deposit": 100,
            "total": 500,
            "balanceMonth": "2027-01",
            "lines": [{"kind":"item","name":"手办","qty":1,"unitPrice":500}],
            "vendorName": "某店",
            "unknown": {"ignored": true}
        }"#;
        let out = parse_payload(
            &s,
            "2026-12-22",
            None,
            &[att("f.json", "application/json", json)],
        );
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert_eq!(out.records.len(), 1);
        let r = &out.records[0];
        assert_eq!(r.origin, "附件 f.json 第 1 条");
        assert_eq!(r.kind.as_deref(), Some("futures"));
        assert_eq!(r.tag.as_deref(), Some("未分类"));
        assert_eq!(f(r, "title"), Some("手办"));
        // Amounts stay raw strings; conversions happen in map.
        assert_eq!(f(r, "deposit"), Some("100"));
        assert_eq!(f(r, "total"), Some("500"));
        assert_eq!(f(r, "balanceMonth"), Some("2027-01"));
        assert_eq!(f(r, "vendorName"), Some("某店"));
        assert_eq!(f(r, "date"), Some("2026-12-22"));
        let lines_raw = f(r, "lines").expect("lines field");
        let lines: Value = serde_json::from_str(lines_raw).expect("lines must be valid JSON");
        assert_eq!(lines[0]["name"], "手办");
        assert_eq!(lines[0]["unitPrice"], 500);
        assert!(!r.fields.contains_key("unknown"));

        // Single object can override the subject kind and set its own tag.
        let s = spot_subject();
        let json = r#"{"kind":"income","amount":"800","account":"日常卡","pool":"oneoff","incomeKind":"oneoff","title":"报销","tag":"收入tag"}"#;
        let out = parse_payload(
            &s,
            "2026-12-22",
            None,
            &[att("inc.json", "application/json", json)],
        );
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert_eq!(out.records.len(), 1);
        assert_eq!(out.records[0].kind.as_deref(), Some("income"));
        assert_eq!(out.records[0].tag.as_deref(), Some("收入tag"));
        assert_eq!(f(&out.records[0], "incomeKind"), Some("oneoff"));
        assert_eq!(f(&out.records[0], "amount"), Some("800"));
    }

    #[test]
    fn json_null_empty_and_bool_values() {
        let s =
            subj("[BF1] spot | date=2026-12-22 | account=日常卡 | title=主题标题 | note=主题备注");
        let json = r#"[{"amount":35,"title":null,"note":"","active":true},{"amount":"35.50","title":"  ","note":"保留"},{"amount":true}]"#;
        let out = parse_payload(
            &s,
            "2026-12-22",
            None,
            &[att("v.json", "application/json", json)],
        );
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert_eq!(out.records.len(), 3);
        // null / "" / whitespace do not override subject defaults.
        assert_eq!(f(&out.records[0], "title"), Some("主题标题"));
        assert_eq!(f(&out.records[0], "note"), Some("主题备注"));
        // String amount keeps trailing zeros.
        assert_eq!(f(&out.records[1], "amount"), Some("35.50"));
        // whitespace-only title does not override the subject title.
        assert_eq!(f(&out.records[1], "title"), Some("主题标题"));
        assert_eq!(f(&out.records[1], "note"), Some("保留"));
        // Boolean scalar becomes "true" (upper layer will reject it as an amount).
        assert_eq!(f(&out.records[2], "amount"), Some("true"));
    }

    #[test]
    fn json_row_errors_skip_only_bad_rows() {
        let s = spot_subject();
        let json = r#"[42, {"kind":"bogus","amount":1}, {"amount":{"x":1},"title":"坏"}, {"amount":[1],"title":"坏2"}, {"amount":35,"title":"好","unknown":{"ignored":true},"note":null}, "str"]"#;
        let out = parse_payload(
            &s,
            "2026-12-22",
            None,
            &[att("bad.json", "application/json", json)],
        );
        assert_eq!(out.records.len(), 1, "{:?}", out.errors);
        assert_eq!(out.errors.len(), 5, "{:?}", out.errors);

        assert_eq!(
            out.errors[0],
            "附件 bad.json 第 1 条：应为 JSON 对象，已跳过"
        );
        assert_eq!(
            out.errors[1],
            "附件 bad.json 第 2 条：未知的记录类型：bogus"
        );
        assert!(
            out.errors[2].starts_with("附件 bad.json 第 3 条：字段 amount 不能是对象"),
            "{:?}",
            out.errors
        );
        assert!(
            out.errors[3].starts_with("附件 bad.json 第 4 条：字段 amount 不能是数组"),
            "{:?}",
            out.errors
        );
        assert_eq!(
            out.errors[4],
            "附件 bad.json 第 6 条：应为 JSON 对象，已跳过"
        );

        let r = &out.records[0];
        assert_eq!(r.origin, "附件 bad.json 第 5 条");
        assert_eq!(f(r, "amount"), Some("35"));
        assert_eq!(f(r, "title"), Some("好"));
        assert_eq!(f(r, "note"), None);
        assert!(!r.fields.contains_key("unknown"));
    }

    #[test]
    fn json_structural_errors() {
        let s = spot_subject();
        let cases: [(&str, &str); 6] = [
            ("", "JSON 内容为空"),
            ("   ", "JSON 内容为空"),
            ("{not json", "JSON 解析失败"),
            ("\"hello\"", "JSON 顶层应为数组或对象"),
            ("123", "JSON 顶层应为数组或对象"),
            ("[]", "JSON 数组为空"),
        ];
        for (json, expected) in cases {
            let out = parse_payload(
                &s,
                "2026-12-22",
                None,
                &[att("x.json", "application/json", json)],
            );
            assert!(out.records.is_empty(), "json {json:?}");
            assert_eq!(out.errors.len(), 1, "json {json:?}: {:?}", out.errors);
            assert!(
                out.errors[0].contains(expected),
                "json {json:?}: {} (expected {expected})",
                out.errors[0]
            );
            assert!(
                out.errors[0].contains("附件 x.json"),
                "missing origin: {}",
                out.errors[0]
            );
        }

        // `items` must be a non-empty array.
        for (json, expected) in [
            (r#"{"items":"x"}"#, "items 字段必须是数组"),
            (r#"{"items":{}}"#, "items 字段必须是数组"),
            (r#"{"items":[]}"#, "items 为空"),
        ] {
            let out = parse_payload(
                &s,
                "2026-12-22",
                None,
                &[att("x.json", "application/json", json)],
            );
            assert!(out.records.is_empty(), "json {json:?}");
            assert_eq!(out.errors.len(), 1, "json {json:?}: {:?}", out.errors);
            assert!(out.errors[0].contains(expected), "{}", out.errors[0]);
        }

        // Invalid top-level default: attachment rejected with one error, no rows.
        let out = parse_payload(
            &s,
            "2026-12-22",
            None,
            &[att(
                "x.json",
                "application/json",
                r#"{"kind":"bogus","items":[{"amount":1}]}"#,
            )],
        );
        assert!(out.records.is_empty());
        assert_eq!(out.errors.len(), 1);
        assert!(
            out.errors[0].contains("未知的记录类型：bogus"),
            "{:?}",
            out.errors
        );

        let out = parse_payload(
            &s,
            "2026-12-22",
            None,
            &[att(
                "x.json",
                "application/json",
                r#"{"amount":{"bad":1},"items":[{"title":"x"}]}"#,
            )],
        );
        assert!(out.records.is_empty());
        assert_eq!(out.errors.len(), 1);
        assert!(
            out.errors[0].contains("字段 amount 不能是对象"),
            "{:?}",
            out.errors
        );

        // A malformed row in `items` is skipped while valid rows survive.
        let out = parse_payload(
            &s,
            "2026-12-22",
            None,
            &[att(
                "x.json",
                "application/json",
                r#"{"items":[{"amount":1},{"amount":{"bad":1}},{"amount":2}]}"#,
            )],
        );
        assert_eq!(out.records.len(), 2);
        assert_eq!(out.errors.len(), 1);
        assert!(
            out.errors[0].starts_with("附件 x.json 第 2 条："),
            "{:?}",
            out.errors
        );
        assert_eq!(out.records[1].origin, "附件 x.json 第 3 条");
    }

    #[test]
    fn data_attachment_errors_prevent_body_and_subject_fallback() {
        let s = subj("[BF1] spot | date=2026-12-22 | account=日常卡 | amount=99 | title=主题标题");

        // Broken JSON + a body record + subject amount: only the attachment error remains.
        let out = parse_payload(
            &s,
            "2026-12-22",
            Some("35 午饭\n"),
            &[att("bad.json", "application/json", "[{")],
        );
        assert!(out.records.is_empty());
        assert_eq!(out.errors.len(), 1, "{:?}", out.errors);
        assert!(out.errors[0].contains("JSON 解析失败"), "{:?}", out.errors);

        // JSON rows all invalid (unknown kind): no subject-only fallback.
        let out = parse_payload(
            &s,
            "2026-12-22",
            None,
            &[att(
                "bad.json",
                "application/json",
                r#"[{"kind":"bogus","amount":1}]"#,
            )],
        );
        assert!(out.records.is_empty());
        assert_eq!(out.errors.len(), 1, "{:?}", out.errors);
        assert!(
            out.errors[0].contains("未知的记录类型：bogus"),
            "{:?}",
            out.errors
        );

        // CSV with only a header: error only, no subject-only fallback.
        let out = parse_payload(
            &s,
            "2026-12-22",
            None,
            &[att("empty.csv", "text/csv", "amount,title\n")],
        );
        assert!(out.records.is_empty());
        assert_eq!(out.errors.len(), 1, "{:?}", out.errors);
        assert!(out.errors[0].contains("CSV 没有数据行"), "{:?}", out.errors);
    }

    #[test]
    fn json_lines_array_only() {
        let s = spot_subject();
        // `lines` as an object is an error; as an array it is kept as a JSON string.
        let json = r#"[{"kind":"futures","amount":1,"lines":{"kind":"item"}},{"kind":"futures","amount":2,"lines":[{"kind":"item","name":"A"}]}]"#;
        let out = parse_payload(
            &s,
            "2026-12-22",
            None,
            &[att("l.json", "application/json", json)],
        );
        assert_eq!(out.records.len(), 1, "{:?}", out.errors);
        assert_eq!(out.errors.len(), 1);
        assert!(
            out.errors[0].contains("字段 lines 必须是数组"),
            "{:?}",
            out.errors
        );
        let r = &out.records[0];
        assert_eq!(r.origin, "附件 l.json 第 2 条");
        assert_eq!(r.kind.as_deref(), Some("futures"));
        let parsed: Value = serde_json::from_str(f(r, "lines").unwrap()).unwrap();
        assert_eq!(parsed[0]["name"], "A");
    }

    #[test]
    fn json_item_limit() {
        let s = spot_subject();
        let mut json = String::from("[");
        for i in 1..=501 {
            if i > 1 {
                json.push(',');
            }
            json.push_str(&format!("{{\"amount\":{i}}}"));
        }
        json.push(']');
        let out = parse_payload(
            &s,
            "2026-12-22",
            None,
            &[att("big.json", "application/json", &json)],
        );
        assert_eq!(out.records.len(), 500);
        assert_eq!(out.errors.len(), 1, "{:?}", out.errors);
        assert_eq!(
            out.errors[0],
            "附件 big.json 第 501 条：数据行超过 500 行上限，已停止解析"
        );
        assert_eq!(f(out.records.last().unwrap(), "amount"), Some("500"));
    }

    #[test]
    fn malformed_payloads_never_panic() {
        let s = spot_subject();
        let weird_attachments = [
            att("a.csv", "text/csv", "\"unclosed,quote\n1,2"),
            att("b.csv", "text/csv", "a,b\n\"x\"\"y\",z\n"),
            att("c.csv", "text/csv", ",,,\n,,,\n"),
            att("d.json", "application/json", "null"),
            att(
                "e.json",
                "application/json",
                "[null, {}, {\"amount\":null}]",
            ),
            att("f.json", "application/json", "{\"items\":[null, {}]}"),
        ];
        for a in &weird_attachments {
            let _ = parse_payload(&s, "2026-12-22", Some("35 午饭"), std::slice::from_ref(a));
        }
        // Weird subjects built without parse_subject must not panic either.
        let odd = SubjectInfo {
            token: None,
            kind: "not-a-kind".to_string(),
            tag: Some("   ".to_string()),
            fields: BTreeMap::new(),
        };
        let out = parse_payload(&odd, "2026-12-22", Some("35 午饭"), &[]);
        assert_eq!(out.records.len(), 0);
        assert!(out.errors[0].contains("未知的记录类型"), "{:?}", out.errors);

        // The same odd subject with a row kind override still works.
        let out = parse_payload(
            &odd,
            "2026-12-22",
            None,
            &[att("k.csv", "text/csv", "kind,amount\nspot,35\n")],
        );
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert_eq!(out.records.len(), 1);
        assert_eq!(out.records[0].kind.as_deref(), Some("spot"));
        // Empty tag is treated as unset.
        assert_eq!(out.records[0].tag, None);
    }

    #[test]
    fn body_and_json_mixed_priority() {
        let s = spot_subject();
        // Two data attachments (JSON array + CSV) are merged in order; body ignored.
        let out = parse_payload(
            &s,
            "2026-12-22",
            Some("99 正文\n"),
            &[
                att("a.json", "application/json", r#"[{"amount":1}]"#),
                att("b.csv", "text/csv", "amount\n2\n"),
            ],
        );
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert_eq!(out.records.len(), 2);
        assert_eq!(out.records[0].origin, "附件 a.json 第 1 条");
        assert_eq!(out.records[1].origin, "附件 b.csv 第 2 行");
        assert_eq!(f(&out.records[0], "amount"), Some("1"));
        assert_eq!(f(&out.records[1], "amount"), Some("2"));
    }

    // Keep the constant list honest: every canonical kind maps back to itself.
    #[test]
    fn kind_list_is_canonical() {
        let kinds = [
            "spot", "accrual", "transfer", "income", "opening", "realize", "futures",
        ];
        for k in kinds {
            assert_eq!(canonical_kind(k), Some(k));
        }
        assert_eq!(canonical_kind("现货"), Some("spot"));
        assert_eq!(canonical_kind(" 收入 "), Some("income"));
        assert_eq!(canonical_kind(""), None);
    }

    #[test]
    fn end_to_end_reminder_reply_roundtrip() {
        // Subject encoded the way reminder::encode_subject emits it (RFC 2047 B).
        let subject_b64 = "UmU6IFtCRjFdIHNwb3QgfCBkYXRlPTIwMjYtMTItMjIgfCBhY2NvdW50PeaXpeW4uOWNoSB8IHBvb2w9cmVjdXJyaW5nIHwgdGFnPeacquWIhuexuw==";
        let make = |body: &str| {
            format!(
                "From: =?UTF-8?B?5byg5LiJ?= <me@example.com>\r\n\
                 To: me@example.com\r\n\
                 Subject: =?UTF-8?B?{subject_b64}?=\r\n\
                 Date: Tue, 22 Dec 2026 17:30:45 +0800\r\n\
                 Message-ID: <m1@example.com>\r\n\
                 MIME-Version: 1.0\r\n\
                 Content-Type: text/plain; charset=utf-8\r\n\
                 Content-Transfer-Encoding: 8bit\r\n\
                 \r\n{body}"
            )
        };
        let decode = |raw: &str| {
            let mail = crate::mail::mime::parse_message(raw.as_bytes()).unwrap();
            assert_eq!(mail.headers.from_addr, "me@example.com");
            assert_eq!(
                mail.headers.subject,
                "Re: [BF1] spot | date=2026-12-22 | account=日常卡 | pool=recurring | tag=未分类"
            );
            let subject = parse_subject(&mail.headers.subject).unwrap();
            parse_payload(
                &subject,
                "2099-01-01",
                mail.body_text.as_deref(),
                &mail.attachments,
            )
        };

        // A typical client reply: user content above `On ... wrote:` + quoted original.
        let out = decode(&make(
            "35 午饭\r\n18 咖啡 | 便利店\r\n\r\nOn Tue, 22 Dec 2026 at 21:00, boxfuture wrote:\r\n> 2026-12-22 还没有记录。\r\n> 35 午饭\r\n",
        ));
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert_eq!(out.records.len(), 2);
        assert_eq!(f(&out.records[0], "amount"), Some("35"));
        assert_eq!(f(&out.records[0], "title"), Some("午饭"));
        assert_eq!(f(&out.records[1], "amount"), Some("18"));
        assert_eq!(f(&out.records[1], "title"), Some("咖啡"));
        assert_eq!(f(&out.records[1], "note"), Some("便利店"));
        // The subject's explicit date wins over the fallback send date.
        assert_eq!(f(&out.records[0], "date"), Some("2026-12-22"));
        assert_eq!(out.records[0].tag.as_deref(), Some("未分类"));
        assert_eq!(out.records[0].origin, "正文第 1 行");
        assert_eq!(out.records[1].origin, "正文第 2 行");

        // Inline reply above the template separator: everything after it is ignored.
        let out = decode(&make(
            "35 午饭\n18 咖啡 | 便利店\n---- 请把回复写在上方 ----\n2026-12-22（今天）还没有记录。\n",
        ));
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert_eq!(out.records.len(), 2);
        assert_eq!(out.records[1].origin, "正文第 2 行");
    }

    #[test]
    fn end_to_end_csv_attachment_roundtrip() {
        let subject_b64 = "W0JGMV0gc3BvdCB8IGFjY291bnQ95pel5bi45Y2hIHwgcG9vbD1yZWN1cnJpbmc=";
        let csv_b64 = "YW1vdW50LHRpdGxlCjM1LOWNiOmlrQozNizlkpbllaEK";
        let raw = format!(
            "From: me@example.com\r\n\
             Subject: =?UTF-8?B?{subject_b64}?=\r\n\
             MIME-Version: 1.0\r\n\
             Content-Type: multipart/mixed; boundary=\"mix\"\r\n\
             \r\n\
             --mix\r\n\
             Content-Type: text/plain; charset=utf-8\r\n\
             \r\n\
             99 正文不应被解析\r\n\
             --mix\r\n\
             Content-Type: text/csv; charset=utf-8\r\n\
             Content-Disposition: attachment; filename*=UTF-8''records.csv\r\n\
             Content-Transfer-Encoding: base64\r\n\
             \r\n\
             {csv_b64}\r\n\
             --mix--\r\n"
        );
        let mail = crate::mail::mime::parse_message(raw.as_bytes()).unwrap();
        assert_eq!(mail.body_text.as_deref(), Some("99 正文不应被解析"));
        assert_eq!(mail.attachments.len(), 1);
        assert_eq!(mail.attachments[0].file_name, "records.csv");
        assert_eq!(mail.attachments[0].mime, "text/csv");

        let subject = parse_subject(&mail.headers.subject).unwrap();
        let out = parse_payload(
            &subject,
            "2026-12-22",
            mail.body_text.as_deref(),
            &mail.attachments,
        );
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert_eq!(out.records.len(), 2);
        assert_eq!(out.records[0].origin, "附件 records.csv 第 2 行");
        assert_eq!(f(&out.records[0], "amount"), Some("35"));
        assert_eq!(f(&out.records[0], "title"), Some("午饭"));
        assert_eq!(out.records[1].origin, "附件 records.csv 第 3 行");
        assert_eq!(f(&out.records[1], "amount"), Some("36"));
        assert_eq!(f(&out.records[1], "title"), Some("咖啡"));
        assert_eq!(f(&out.records[0], "account"), Some("日常卡"));
        assert_eq!(f(&out.records[0], "date"), Some("2026-12-22"));
        assert_eq!(f(&out.records[0], "pool"), Some("recurring"));
    }

    #[test]
    fn end_to_end_with_real_reminder_mail() {
        let conn = crate::db::open_memory().unwrap();
        crate::db::setup_defaults(&conn).unwrap();
        crate::db::set_setting(&conn, "mail_address", "me@example.com").unwrap();
        crate::db::set_setting(&conn, "mail_reminder_enabled", "1").unwrap();
        crate::db::set_setting(&conn, "mail_reminder_time", "21:00").unwrap();
        crate::db::set_setting(&conn, "mail_reminder_account", "acc_daily").unwrap();
        crate::db::set_setting(&conn, "mail_reminder_since", "2026-12-20").unwrap();
        crate::db::set_setting(&conn, "mail_reminder_tag", "餐 | 饮").unwrap();

        let sent =
            crate::mail::reminder::build_reminder_mail(&conn, "2026-12-22", "2026-12-22", false)
                .expect("reminder mail should build");
        let parsed = crate::mail::mime::parse_message(&sent.raw).unwrap();
        assert_eq!(parsed.headers.from_addr, "me@example.com");
        assert_eq!(parsed.headers.subject, sent.subject);
        assert_eq!(
            parsed.headers.subject,
            "[BF1] spot | date=2026-12-22 | account=日常卡 | pool=recurring | tag=\"餐 | 饮\""
        );
        // The sync layer skips our own reminder/test mail via this header.
        assert_eq!(
            parsed
                .headers
                .headers
                .get("x-boxfuture")
                .map(String::as_str),
            Some("reminder")
        );
        assert!(!parsed.headers.auto_submitted);
        let body = parsed.body_text.clone().expect("base64 body should decode");
        assert_eq!(body, sent.body);
        assert!(body.starts_with("---- 请把回复写在上方 ----\n"));

        let subject = parse_subject(&parsed.headers.subject).unwrap();
        assert_eq!(subject.kind, "spot");
        assert_eq!(subject.tag.as_deref(), Some("餐 | 饮"));
        assert_eq!(
            subject.fields.get("date").map(String::as_str),
            Some("2026-12-22")
        );

        // The untouched template body must not be mistaken for ledger records.
        let untouched = parse_payload(&subject, "2026-12-22", Some(&body), &parsed.attachments);
        assert!(untouched.records.is_empty());
        assert_eq!(untouched.errors.len(), 1);
        assert!(
            untouched.errors[0].starts_with("没有识别到记录"),
            "{:?}",
            untouched.errors
        );

        // Inline reply: the user writes above the quoted/template body. The template's
        // leading separator stops parsing before the example lines.
        let inline_reply = format!("35 午饭\n18 咖啡 | 便利店\n{body}");
        let out = parse_payload(
            &subject,
            "2099-01-01",
            Some(&inline_reply),
            &parsed.attachments,
        );
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert_eq!(out.records.len(), 2);
        assert_eq!(f(&out.records[0], "date"), Some("2026-12-22"));
        assert_eq!(f(&out.records[0], "account"), Some("日常卡"));
        assert_eq!(f(&out.records[0], "pool"), Some("recurring"));
        assert_eq!(out.records[0].tag.as_deref(), Some("餐 | 饮"));
        assert_eq!(f(&out.records[0], "amount"), Some("35"));
        assert_eq!(f(&out.records[0], "title"), Some("午饭"));
        assert_eq!(f(&out.records[1], "amount"), Some("18"));
        assert_eq!(f(&out.records[1], "title"), Some("咖啡"));
        assert_eq!(f(&out.records[1], "note"), Some("便利店"));
        assert_eq!(out.records[0].kind.as_deref(), Some("spot"));

        // Client-style reply: user content above a quoted original.
        let quoted_original: String = body
            .lines()
            .map(|l| format!("> {l}"))
            .collect::<Vec<_>>()
            .join("\n");
        let client_reply = format!(
            "35 午饭\n\nOn Tue, 22 Dec 2026 at 21:00, boxfuture <me@example.com> wrote:\n{quoted_original}\n"
        );
        let out = parse_payload(
            &subject,
            "2099-01-01",
            Some(&client_reply),
            &parsed.attachments,
        );
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert_eq!(out.records.len(), 1);
        assert_eq!(f(&out.records[0], "amount"), Some("35"));
        assert_eq!(f(&out.records[0], "title"), Some("午饭"));
    }
}

//! MIME / RFC 5322 / RFC 2047 parsing for the mail sync feature.
//!
//! This module is pure (no DB, no network, no file IO). It is deliberately tolerant:
//! malformed messages, broken base64/quoted-printable, bad charsets and malformed
//! multipart bodies are salvaged instead of rejected, and nothing here panics on
//! arbitrary input.
//!
//! Public contract:
//! - [`parse_headers`] parses only the header block (header-only IMAP fetch or full message).
//! - [`parse_message`] parses a full RFC 5322 / MIME message.
//! - [`decode_text`] decodes bytes with a MIME charset name (UTF-8, GBK/GB18030, Big5, ...).
//!
//! Design notes:
//! - Attachments keep the decoded transfer bytes **without** charset conversion; the
//!   protocol layer decodes text data attachments with [`decode_text`].
//! - `text/html` is only used as a body fallback (converted to plain text) and never
//!   duplicated into `attachments`, unless it is explicitly an attachment.
//! - The first non-empty `text/plain` part wins; otherwise the first non-empty
//!   `text/html` part is converted to text.
//! - Any leaf that is not a plain inline `text/plain` / `text/html` part is collected
//!   into `attachments` (the upper layer only consumes CSV/JSON data attachments).
//! - Unknown transfer encodings / charsets are passed through or decoded lossily.

use std::collections::BTreeMap;

use chrono::{DateTime, FixedOffset, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone};

/// 1 MiB is enforced by the protocol layer; mime.rs does not impose attachment limits.
const MAX_MIME_DEPTH: usize = 32;

#[derive(Debug, Clone, Default)]
pub struct MailAttachment {
    pub file_name: String,
    pub mime: String,
    pub charset: Option<String>,
    /// Transfer-decoded bytes of the attachment (no charset conversion).
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Default)]
pub struct MailHeaders {
    /// Bare sender address, lowercased.
    pub from_addr: String,
    pub from_raw: String,
    /// RFC 2047-decoded subject.
    pub subject: String,
    /// Message-ID without the surrounding angle brackets.
    pub message_id: Option<String>,
    /// Local send time formatted as `YYYY-MM-DDTHH:MM:SS`.
    pub sent_at: Option<String>,
    /// Auto-Submitted (not "no"), X-Autoreply, X-Autorespond, Precedence: bulk/junk/list, etc.
    pub auto_submitted: bool,
    /// Lowercased header name -> unfolded raw value.
    pub headers: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default)]
pub struct ParsedMail {
    pub headers: MailHeaders,
    /// Decoded text/plain body (or an HTML fallback converted to text).
    pub body_text: Option<String>,
    pub attachments: Vec<MailAttachment>,
}

// ---------------------------------------------------------------------------
// Public entry points
// ---------------------------------------------------------------------------

/// Parse only the header block. Accepts a header-only IMAP fetch or a full message.
///
/// The header block ends at the first empty line (CRLF, LF or lone CR line ending);
/// if there is no empty line the whole input is treated as headers. Malformed input
/// yields an empty/partial header set rather than an error.
pub fn parse_headers(raw: &[u8]) -> Result<MailHeaders, String> {
    let raw = strip_utf8_bom(raw);
    let (header_end, _) = find_header_end(raw);
    let map = parse_header_block(&raw[..header_end]);
    Ok(build_mail_headers(map))
}

/// Parse a full RFC 5322/MIME message. Malformed messages are salvaged where possible.
pub fn parse_message(raw: &[u8]) -> Result<ParsedMail, String> {
    let raw = strip_utf8_bom(raw);
    let (header_map, body) = split_entity(raw);
    let headers = build_mail_headers(header_map.clone());

    let mut collector = Collector::default();
    walk_entity(&header_map, body, 0, &mut collector);

    let body_text = choose_body_text(collector.plain, collector.html);

    Ok(ParsedMail {
        headers,
        body_text,
        attachments: collector.attachments,
    })
}

/// Decode bytes using a MIME charset name (UTF-8, GBK/GB18030, Big5, Latin-1, ...).
///
/// A leading UTF-8 BOM is always stripped. Unknown charsets fall back to UTF-8 lossy.
/// Empty/`None` charset means UTF-8. `us-ascii` is decoded as UTF-8 (tolerant).
pub fn decode_text(bytes: &[u8], charset: Option<&str>) -> String {
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    if bytes.is_empty() {
        return String::new();
    }
    let cs = charset
        .unwrap_or("")
        .trim()
        .trim_matches('"')
        .trim()
        .to_ascii_lowercase();
    match cs.as_str() {
        "" | "utf-8" | "utf8" | "unicode-1-1-utf-8" | "us-ascii" | "ascii" | "ansi_x3.4-1968"
        | "csascii" | "iso-ir-6" => utf8_lossy(bytes),
        "gbk" | "gb2312" | "gb18030" | "x-gbk" | "cp936" | "ms936" | "gb_2312-80" | "gb2312-80"
        | "csgb2312" | "euc-cn" | "x-gb2312" => {
            decode_cp(bytes, 936).unwrap_or_else(|| utf8_lossy(bytes))
        }
        "big5" | "big-5" | "cp950" | "ms950" | "x-x-big5" | "csbig5" => {
            decode_cp(bytes, 950).unwrap_or_else(|| utf8_lossy(bytes))
        }
        "windows-1252" | "cp1252" | "win1252" | "windows1252" | "x-cp1252" => {
            decode_cp(bytes, 1252).unwrap_or_else(|| utf8_lossy(bytes))
        }
        // Per the protocol contract, ISO-8859-1 / Latin-1 map bytes 1:1 to Unicode
        // (unlike Windows-1252, 0x80..0x9F stay C1 controls).
        "iso-8859-1" | "iso8859-1" | "iso_8859-1" | "latin1" | "latin-1" | "l1" | "ibm819"
        | "cp819" => bytes.iter().map(|&b| b as char).collect(),
        _ => utf8_lossy(bytes),
    }
}

fn utf8_lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn strip_utf8_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes)
}

// ---------------------------------------------------------------------------
// Charset helpers
// ---------------------------------------------------------------------------

#[cfg(windows)]
fn decode_cp(bytes: &[u8], codepage: u32) -> Option<String> {
    use windows_sys::Win32::Globalization::MultiByteToWideChar;
    if bytes.is_empty() {
        return Some(String::new());
    }
    let len = i32::try_from(bytes.len()).ok()?;
    // First call: required UTF-16 code units.
    let needed =
        unsafe { MultiByteToWideChar(codepage, 0, bytes.as_ptr(), len, std::ptr::null_mut(), 0) };
    if needed <= 0 {
        return None;
    }
    let mut buf: Vec<u16> = vec![0u16; needed as usize];
    let written =
        unsafe { MultiByteToWideChar(codepage, 0, bytes.as_ptr(), len, buf.as_mut_ptr(), needed) };
    if written <= 0 {
        return None;
    }
    buf.truncate(written as usize);
    Some(String::from_utf16_lossy(&buf))
}

#[cfg(not(windows))]
fn decode_cp(bytes: &[u8], codepage: u32) -> Option<String> {
    if codepage != 1252 {
        // GBK / Big5 are only available through the Windows code page API; fall back
        // to UTF-8 lossy on other platforms (callers handle `None`).
        return None;
    }
    Some(decode_cp1252(bytes))
}

#[cfg(not(windows))]
fn decode_cp1252(bytes: &[u8]) -> String {
    const HIGH: [char; 32] = [
        '\u{20AC}', '\u{0081}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}',
        '\u{2021}', '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{008D}',
        '\u{017D}', '\u{008F}', '\u{0090}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}',
        '\u{2022}', '\u{2013}', '\u{2014}', '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}',
        '\u{0153}', '\u{009D}', '\u{017E}', '\u{0178}',
    ];
    bytes
        .iter()
        .map(|&b| {
            if (0x80..=0x9F).contains(&b) {
                HIGH[(b - 0x80) as usize]
            } else {
                b as char
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Header block parsing
// ---------------------------------------------------------------------------

fn trim_bytes_ws(mut b: &[u8]) -> &[u8] {
    while let Some((first, rest)) = b.split_first() {
        if first.is_ascii_whitespace() {
            b = rest;
        } else {
            break;
        }
    }
    while let Some((last, rest)) = b.split_last() {
        if last.is_ascii_whitespace() {
            b = rest;
        } else {
            break;
        }
    }
    b
}

/// Locate the header/body split: `(header_end, body_start)`.
///
/// The header ends at the first empty line (CRLF, LF or lone CR). If there is no
/// empty line, the whole input is treated as headers (`body_start == len`).
fn find_header_end(raw: &[u8]) -> (usize, usize) {
    let mut pos = 0usize;
    while pos < raw.len() {
        let mut i = pos;
        while i < raw.len() && raw[i] != b'\n' && raw[i] != b'\r' {
            i += 1;
        }
        if i >= raw.len() {
            return (raw.len(), raw.len());
        }
        let next = if raw[i] == b'\r' {
            if i + 1 < raw.len() && raw[i + 1] == b'\n' {
                i + 2
            } else {
                i + 1
            }
        } else {
            i + 1
        };
        if i == pos {
            // Empty line: end of header.
            return (pos, next);
        }
        pos = next;
    }
    (raw.len(), raw.len())
}

/// Parse a header block (bytes before the empty line) into lowercased name -> unfolded raw value.
///
/// - Line endings: CRLF, LF, lone CR.
/// - Folding: continuation lines (leading SP/HTAB) are joined with a single space.
/// - Repeated headers: the last occurrence wins.
/// - Values are decoded as UTF-8; invalid UTF-8 is retried as GBK/CP936 (common for
///   raw 8-bit Chinese headers), then lossy UTF-8 as a last resort.
fn parse_header_block(header_bytes: &[u8]) -> BTreeMap<String, String> {
    let mut unfolded: Vec<Vec<u8>> = Vec::new();
    let mut pos = 0usize;
    while pos < header_bytes.len() {
        let mut i = pos;
        while i < header_bytes.len() && header_bytes[i] != b'\n' && header_bytes[i] != b'\r' {
            i += 1;
        }
        let line = &header_bytes[pos..i];
        pos = if i >= header_bytes.len() {
            header_bytes.len()
        } else if header_bytes[i] == b'\r' {
            if i + 1 < header_bytes.len() && header_bytes[i + 1] == b'\n' {
                i + 2
            } else {
                i + 1
            }
        } else {
            i + 1
        };
        if line.is_empty() {
            continue;
        }
        if line[0] == b' ' || line[0] == b'\t' {
            if let Some(last) = unfolded.last_mut() {
                let cont = trim_bytes_ws(line);
                if !cont.is_empty() {
                    while last.last().is_some_and(|b| b.is_ascii_whitespace()) {
                        last.pop();
                    }
                    if !last.is_empty() {
                        last.push(b' ');
                    }
                    last.extend_from_slice(cont);
                }
            }
        } else {
            unfolded.push(line.to_vec());
        }
    }

    let mut map = BTreeMap::new();
    for line in unfolded {
        let Some(colon) = line.iter().position(|b| *b == b':') else {
            continue;
        };
        let name = String::from_utf8_lossy(&line[..colon])
            .trim()
            .to_ascii_lowercase();
        if name.is_empty() {
            continue;
        }
        let value_bytes = trim_bytes_ws(&line[colon + 1..]);
        let value = decode_header_value(value_bytes);
        map.insert(name, value);
    }
    map
}

/// Decode raw header bytes: UTF-8 if valid, else GBK/CP936 (Windows), else lossy UTF-8.
fn decode_header_value(bytes: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    decode_text(bytes, Some("gb18030"))
}

fn build_mail_headers(map: BTreeMap<String, String>) -> MailHeaders {
    let from_raw = map.get("from").cloned().unwrap_or_default();
    let from_addr = extract_single_address(&from_raw);
    let subject_raw = map.get("subject").map(String::as_str).unwrap_or("");
    let subject = rfc2047_decode(subject_raw);
    let subject = subject
        .trim()
        .trim_start_matches('\u{feff}')
        .trim()
        .to_string();
    let message_id = map.get("message-id").and_then(|v| clean_message_id(v));
    let sent_at = map.get("date").and_then(|v| parse_date_header(v));
    let auto_submitted = is_auto_submitted(&map);
    MailHeaders {
        from_addr,
        from_raw,
        subject,
        message_id,
        sent_at,
        auto_submitted,
        headers: map,
    }
}

fn clean_message_id(raw: &str) -> Option<String> {
    let v = raw.trim();
    if v.is_empty() {
        return None;
    }
    // Prefer the first `<...>` token (comments may precede it); otherwise use the value.
    let inner = if let Some(lt) = v.find('<') {
        match v[lt + 1..].find('>') {
            Some(rel) => &v[lt + 1..lt + 1 + rel],
            None => v,
        }
    } else {
        v
    };
    let cleaned = inner
        .trim()
        .trim_matches(|c: char| c == '<' || c == '>' || c.is_whitespace());
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned.to_string())
    }
}

fn is_auto_submitted(map: &BTreeMap<String, String>) -> bool {
    if let Some(v) = map.get("auto-submitted") {
        let first = v
            .trim()
            .split(';')
            .next()
            .unwrap_or("")
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        // "Auto-Submitted: no" is the only value meaning a normal (non-automatic) message.
        if first != "no" {
            return true;
        }
    }
    if map.contains_key("x-autoreply") || map.contains_key("x-autorespond") {
        return true;
    }
    if let Some(v) = map.get("precedence") {
        let first = v
            .trim()
            .split(';')
            .next()
            .unwrap_or("")
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if matches!(
            first.as_str(),
            "bulk" | "junk" | "list" | "auto_reply" | "auto-reply" | "auto-replied"
        ) {
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Address / Date helpers
// ---------------------------------------------------------------------------

/// Remove RFC 5322 comments `( ... )` (possibly nested) while preserving quoted strings.
fn strip_comments(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_quote = false;
    let mut escape = false;
    let mut depth: usize = 0;
    for ch in s.chars() {
        if depth == 0 {
            if in_quote {
                out.push(ch);
                if escape {
                    escape = false;
                } else if ch == '\\' {
                    escape = true;
                } else if ch == '"' {
                    in_quote = false;
                }
            } else {
                match ch {
                    '"' => {
                        in_quote = true;
                        out.push(ch);
                    }
                    '(' => depth = 1,
                    ')' => out.push(ch),
                    _ => out.push(ch),
                }
            }
        } else if ch == '(' {
            depth += 1;
        } else if ch == ')' {
            depth -= 1;
            if depth == 0 {
                out.push(' ');
            }
        }
    }
    out
}

/// Split an address list into rough tokens (whitespace/comma outside quotes).
fn address_tokens(s: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_quote = false;
    let mut escape = false;
    for ch in s.chars() {
        if in_quote {
            if escape {
                cur.push(ch);
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_quote = false;
            } else {
                cur.push(ch);
            }
        } else {
            match ch {
                '"' => in_quote = true,
                c if c.is_whitespace() || c == ',' => {
                    if !cur.is_empty() {
                        tokens.push(std::mem::take(&mut cur));
                    }
                }
                c => cur.push(c),
            }
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

fn normalize_address(raw: &str) -> Option<String> {
    let compact: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
    let s = compact.trim_matches(|c: char| {
        matches!(
            c,
            '<' | '>' | '"' | '\'' | ',' | ';' | '(' | ')' | '[' | ']' | ':'
        )
    });
    if s.is_empty() {
        return None;
    }
    // `mailto:` prefix is occasionally seen in From headers.
    let s = if s
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("mailto:"))
    {
        &s[7..]
    } else {
        s
    };
    let (local, domain) = s.rsplit_once('@')?;
    if local.is_empty() || domain.is_empty() || local.contains('@') || domain.contains('@') {
        return None;
    }
    if domain.starts_with('.') || domain.ends_with('.') || domain.contains("..") {
        return None;
    }
    Some(s.to_lowercase())
}

/// Split an address list on commas that are outside quoted strings and angle brackets.
fn split_address_list(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut in_quote = false;
    let mut escape = false;
    let mut angle_depth = 0usize;
    for (idx, ch) in s.char_indices() {
        if in_quote {
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_quote = false;
            }
            continue;
        }
        match ch {
            '"' => in_quote = true,
            '<' => angle_depth += 1,
            '>' => angle_depth = angle_depth.saturating_sub(1),
            ',' if angle_depth == 0 => {
                out.push(&s[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    out.push(&s[start..]);
    out
}

/// Return the content of the first `<...>` outside quoted strings, if any.
fn find_angle_content(s: &str) -> Option<&str> {
    let mut in_quote = false;
    let mut escape = false;
    let mut start: Option<usize> = None;
    for (idx, ch) in s.char_indices() {
        if in_quote {
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_quote = false;
            }
            continue;
        }
        match ch {
            '"' => in_quote = true,
            '<' => {
                if start.is_none() {
                    start = Some(idx + 1);
                }
            }
            '>' => {
                if let Some(st) = start {
                    return Some(&s[st..idx]);
                }
            }
            _ => {}
        }
    }
    None
}

/// Extract the first e-mail address from a From header value (in list order).
fn extract_single_address(raw: &str) -> String {
    if raw.trim().is_empty() {
        return String::new();
    }
    let decoded = rfc2047_decode(raw);
    let cleaned = strip_comments(&decoded);
    for segment in split_address_list(&cleaned) {
        // 1. Angle-addr in this mailbox.
        if let Some(inner) = find_angle_content(segment) {
            if let Some(addr) = normalize_address(inner) {
                return addr;
            }
        }
        // 2. Bare addr-spec in this mailbox.
        for token in address_tokens(segment) {
            if !token.contains('@') || token.contains('<') || token.contains('>') {
                continue;
            }
            let candidate = token
                .trim()
                .trim_matches(|c: char| matches!(c, '<' | '>' | '"' | '\'' | ',' | ';' | ':'));
            if let Some(addr) = normalize_address(candidate) {
                return addr;
            }
        }
    }
    String::new()
}

fn is_weekday_name(tok: &str) -> bool {
    matches!(
        tok.trim()
            .trim_end_matches(',')
            .to_ascii_lowercase()
            .as_str(),
        "mon"
            | "monday"
            | "tue"
            | "tues"
            | "tuesday"
            | "wed"
            | "weds"
            | "wednesday"
            | "thu"
            | "thur"
            | "thurs"
            | "thursday"
            | "fri"
            | "friday"
            | "sat"
            | "saturday"
            | "sun"
            | "sunday"
    )
}

fn month_number(tok: &str) -> Option<u32> {
    match tok
        .trim()
        .trim_end_matches(',')
        .to_ascii_lowercase()
        .as_str()
    {
        "jan" | "january" => Some(1),
        "feb" | "february" => Some(2),
        "mar" | "march" => Some(3),
        "apr" | "april" => Some(4),
        "may" => Some(5),
        "jun" | "june" => Some(6),
        "jul" | "july" => Some(7),
        "aug" | "august" => Some(8),
        "sep" | "sept" | "september" => Some(9),
        "oct" | "october" => Some(10),
        "nov" | "november" => Some(11),
        "dec" | "december" => Some(12),
        _ => None,
    }
}

fn parse_digits(raw: &str) -> Option<u32> {
    let s = raw.trim();
    if s.is_empty() || s.len() > 4 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u32>().ok()
}

fn parse_time_token(raw: &str) -> Option<(u32, u32, u32)> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    // Ignore fractional seconds (`10:00:00.123`).
    let s = s.split('.').next().unwrap_or(s);
    let mut parts = s.split(':');
    let h_s = parts.next()?;
    let m_s = parts.next()?;
    let sec_s = parts.next();
    if parts.next().is_some() {
        return None;
    }
    if !h_s.bytes().all(|b| b.is_ascii_digit())
        || !m_s.bytes().all(|b| b.is_ascii_digit())
        || h_s.is_empty()
        || m_s.is_empty()
        || h_s.len() > 2
        || m_s.len() > 2
    {
        return None;
    }
    let h = h_s.parse::<u32>().ok()?;
    let m = m_s.parse::<u32>().ok()?;
    let sec = match sec_s {
        None => 0,
        Some(t) => {
            if t.is_empty() || t.len() > 2 || !t.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            // Leap second -> clamp to 59 (chrono rejects 60).
            t.parse::<u32>().ok()?.min(59)
        }
    };
    if h > 23 || m > 59 {
        return None;
    }
    Some((h, m, sec))
}

fn parse_numeric_offset(raw: &str) -> Option<FixedOffset> {
    let t = raw.trim();
    let (sign, rest) = if let Some(r) = t.strip_prefix('-') {
        (-1i32, r.trim())
    } else if let Some(r) = t.strip_prefix('+') {
        (1i32, r.trim())
    } else {
        return None;
    };
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit() || b == b':') {
        return None;
    }
    let (h_s, m_s): (&str, &str) = match rest.find(':') {
        Some(i) => (&rest[..i], &rest[i + 1..]),
        None => match rest.len() {
            1 | 2 => (rest, "0"),
            3 => (&rest[..1], &rest[1..]),
            4 => (&rest[..2], &rest[2..]),
            _ => return None,
        },
    };
    if h_s.is_empty() || h_s.len() > 2 || m_s.len() > 2 || m_s.is_empty() {
        return None;
    }
    if !h_s.bytes().all(|b| b.is_ascii_digit()) || !m_s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let h = h_s.parse::<i32>().ok()?;
    let m = m_s.parse::<i32>().ok()?;
    if h > 23 || m > 59 {
        return None;
    }
    FixedOffset::east_opt(sign * (h * 3600 + m * 60))
}

fn parse_zone_offset(raw: &str) -> Option<FixedOffset> {
    let t = raw
        .trim()
        .trim_matches(|c: char| c == '(' || c == ')' || c == ',');
    if t.is_empty() {
        return None;
    }
    if t.starts_with('+') || t.starts_with('-') {
        return parse_numeric_offset(t);
    }
    let upper = t.to_ascii_uppercase();
    for prefix in ["GMT", "UTC"] {
        if let Some(rest) = upper.strip_prefix(prefix) {
            let rest_orig = &t[prefix.len()..];
            if rest.is_empty() {
                return FixedOffset::east_opt(0);
            }
            if rest_orig.starts_with('+') || rest_orig.starts_with('-') {
                return parse_numeric_offset(rest_orig);
            }
        }
    }
    match upper.as_str() {
        "UT" | "GMT" | "UTC" | "Z" => FixedOffset::east_opt(0),
        // RFC 2822 obsolete zone names (US zones per the RFC).
        "EST" => FixedOffset::east_opt(-5 * 3600),
        "EDT" => FixedOffset::east_opt(-4 * 3600),
        "CST" => FixedOffset::east_opt(-6 * 3600),
        "CDT" => FixedOffset::east_opt(-5 * 3600),
        "MST" => FixedOffset::east_opt(-7 * 3600),
        "MDT" => FixedOffset::east_opt(-6 * 3600),
        "PST" => FixedOffset::east_opt(-8 * 3600),
        "PDT" => FixedOffset::east_opt(-7 * 3600),
        _ => {
            // Military single-letter zones (RFC 2822 §4.3): A=+1 .. M=+12, N=-1 .. Y=-12.
            let bytes = upper.as_bytes();
            if bytes.len() == 1 {
                let hours: i32 = match bytes[0] {
                    b'A'..=b'I' => (bytes[0] - b'A' + 1) as i32,
                    b'K'..=b'M' => (bytes[0] - b'A') as i32,
                    b'N'..=b'Y' => -((bytes[0] - b'N' + 1) as i32),
                    _ => return None,
                };
                return FixedOffset::east_opt(hours * 3600);
            }
            None
        }
    }
}

/// Tolerant RFC 2822 date parser: handles missing weekday, 1/2-digit day, 2-digit year,
/// seconds-less times, numeric/`GMT`/obsolete named zones, trailing comments and
/// ctime-like `Jul 01 10:00:00 2025` layouts. Returns the wall-clock time plus the
/// explicit zone if one was recognised (a floating date without a zone is interpreted
/// as local time by the caller).
fn parse_rfc2822_tolerant(input: &str) -> Option<(NaiveDateTime, Option<FixedOffset>)> {
    let without_commas: String = input
        .chars()
        .map(|c| if c == ',' { ' ' } else { c })
        .collect();
    let tokens: Vec<&str> = without_commas.split_whitespace().collect();
    if tokens.is_empty() {
        return None;
    }
    let mut idx = 0usize;
    if is_weekday_name(tokens[0]) {
        idx = 1;
    }
    if idx >= tokens.len() {
        return None;
    }

    let day_s: &str;
    let month_s: &str;
    let year_s: &str;
    let mut time_s: Option<&str> = None;
    let mut rest: &[&str];

    if month_number(tokens[idx]).is_some() {
        // Month-first layouts: ctime (`Jul 01 10:00:00 2025`) or `Jul 01 2025 10:00:00`.
        if idx + 3 < tokens.len() && tokens[idx + 2].contains(':') {
            month_s = tokens[idx];
            day_s = tokens[idx + 1];
            time_s = Some(tokens[idx + 2]);
            year_s = tokens[idx + 3];
            rest = &tokens[idx + 4..];
        } else if idx + 2 < tokens.len() {
            month_s = tokens[idx];
            day_s = tokens[idx + 1];
            year_s = tokens[idx + 2];
            rest = &tokens[idx + 3..];
        } else {
            return None;
        }
    } else {
        if idx + 2 >= tokens.len() {
            return None;
        }
        day_s = tokens[idx];
        month_s = tokens[idx + 1];
        year_s = tokens[idx + 2];
        rest = &tokens[idx + 3..];
    }

    if time_s.is_none() {
        if let Some(first) = rest.first() {
            if first.contains(':') {
                time_s = Some(first);
                rest = &rest[1..];
            }
        }
    }
    let zone = rest.iter().find_map(|t| parse_zone_offset(t));

    let day = parse_digits(day_s)?;
    let month = month_number(month_s)?;
    let year_raw = parse_digits(year_s)?;
    let year: i32 = match year_s.trim().len() {
        2 => {
            if year_raw <= 49 {
                2000 + year_raw as i32
            } else {
                1900 + year_raw as i32
            }
        }
        3 => 1900 + year_raw as i32,
        4 => year_raw as i32,
        _ => return None,
    };
    if !(1..=9999).contains(&year) || !(1..=31).contains(&day) {
        return None;
    }
    let (h, m, sec) = match time_s {
        Some(t) => parse_time_token(t)?,
        None => (0, 0, 0),
    };
    let date = NaiveDate::from_ymd_opt(year, month, day)?;
    let time = NaiveTime::from_hms_opt(h, m, sec)?;
    let naive = NaiveDateTime::new(date, time);
    Some((naive, zone))
}

fn parse_date_header(raw: &str) -> Option<String> {
    let cleaned = strip_comments(raw);
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        return None;
    }
    if let Some((naive, zone)) = parse_rfc2822_tolerant(cleaned) {
        let local = match zone {
            Some(offset) => offset
                .from_local_datetime(&naive)
                .single()?
                .with_timezone(&Local),
            // No recognised zone: treat the wall-clock time as local time. (RFC 2822
            // requires a zone; this only fires for malformed/unzoned dates.)
            None => match Local.from_local_datetime(&naive).single() {
                Some(dt) => dt,
                None => naive.and_utc().with_timezone(&Local),
            },
        };
        return Some(local.format("%Y-%m-%dT%H:%M:%S").to_string());
    }
    let dt = DateTime::parse_from_rfc2822(cleaned)
        .ok()
        .or_else(|| DateTime::parse_from_rfc3339(cleaned).ok())?;
    Some(
        dt.with_timezone(&Local)
            .format("%Y-%m-%dT%H:%M:%S")
            .to_string(),
    )
}

// ---------------------------------------------------------------------------
// RFC 2047 encoded words
// ---------------------------------------------------------------------------

/// Decode RFC 2047 encoded words (`=?charset?B?...?=` / `=?charset?Q?...?=`) in a header
/// value or filename. Whitespace between adjacent encoded words is dropped; plain text is
/// preserved; malformed encoded words are kept verbatim.
fn rfc2047_decode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut pending_ws = String::new();
    let mut prev_ew = false;
    let mut i = 0usize;
    while i < input.len() {
        if input[i..].starts_with("=?") {
            if let Some((decoded, end)) = decode_encoded_word(input, i) {
                if !pending_ws.is_empty() {
                    if !prev_ew {
                        out.push_str(&pending_ws);
                    }
                    pending_ws.clear();
                }
                out.push_str(&decoded);
                prev_ew = true;
                i = end;
                continue;
            }
        }
        // Copy plain text up to the next candidate encoded word.
        let rest = &input[i..];
        let search_from = if rest.starts_with("=?") { 2 } else { 0 };
        let end_rel = match rest[search_from..].find("=?") {
            Some(p) => search_from + p,
            None => rest.len(),
        };
        let chunk = &rest[..end_rel];
        if chunk.chars().all(|c| matches!(c, ' ' | '\t' | '\r' | '\n')) {
            pending_ws.push_str(chunk);
        } else {
            out.push_str(&pending_ws);
            pending_ws.clear();
            out.push_str(chunk);
            prev_ew = false;
        }
        i += end_rel;
    }
    out.push_str(&pending_ws);
    out
}

/// Try to decode an encoded word starting at byte offset `start` (which points at `=?`).
/// Returns `(decoded_text, end_offset)` or `None` if it is not a valid encoded word.
fn decode_encoded_word(input: &str, start: usize) -> Option<(String, usize)> {
    let rest = &input[start + 2..];
    // Parse structurally (`=?charset?encoding?text?=`) instead of searching for the
    // first `?=`: a Q-encoded word whose text starts with `=XX` produces `?=XX`, which
    // would otherwise be mistaken for the terminator.
    let q1 = rest.find('?')?;
    let charset_raw = &rest[..q1];
    let after_charset = &rest[q1 + 1..];
    let q2 = after_charset.find('?')?;
    let encoding = &after_charset[..q2];
    let after_encoding = &after_charset[q2 + 1..];
    let close_rel = after_encoding.find("?=")?;
    let text = &after_encoding[..close_rel];
    let end = start + 2 + q1 + 1 + q2 + 1 + close_rel + 2;
    // RFC 2231 language suffix: `charset*lang`.
    let charset = charset_raw.split('*').next().unwrap_or("").trim();
    let charset = if charset.is_empty() { "utf-8" } else { charset };
    let enc = encoding.trim();
    let bytes = if enc.eq_ignore_ascii_case("b") {
        let decoded = base64_decode_lenient(text.as_bytes());
        if decoded.is_empty() && !text.trim().is_empty() {
            // Invalid base64 content: keep the raw encoded word.
            return None;
        }
        decoded
    } else if enc.eq_ignore_ascii_case("q") {
        q_decode(text.as_bytes())
    } else {
        return None;
    };
    Some((decode_text(&bytes, Some(charset)), end))
}

/// RFC 2047 Q-encoding: `_` -> space, `=XX` -> byte, everything else literal.
fn q_decode(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0usize;
    while i < input.len() {
        let b = input[i];
        if b == b'_' {
            out.push(b' ');
            i += 1;
        } else if b == b'=' && i + 2 < input.len() {
            match (hex_val(input[i + 1]), hex_val(input[i + 2])) {
                (Some(h), Some(l)) => {
                    out.push((h << 4) | l);
                    i += 3;
                }
                _ => {
                    out.push(b);
                    i += 1;
                }
            }
        } else {
            out.push(b);
            i += 1;
        }
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Tolerant base64 decoder: ignores whitespace and any non-alphabet character (including
/// `=`, so missing/extra padding is fine), and accepts input without padding.
fn base64_decode_lenient(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4 + 3);
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    for &b in input {
        let v: u32 = match b {
            b'A'..=b'Z' => (b - b'A') as u32,
            b'a'..=b'z' => (b - b'a' + 26) as u32,
            b'0'..=b'9' => (b - b'0' + 52) as u32,
            b'+' => 62,
            b'/' => 63,
            // Padding, URL-safe characters and other junk are simply skipped.
            _ => continue,
        };
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((acc >> bits) & 0xFF) as u8);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Transfer encodings (base64 / quoted-printable)
// ---------------------------------------------------------------------------

fn transfer_encoding(headers: &BTreeMap<String, String>) -> String {
    headers
        .get("content-transfer-encoding")
        .map(|v| {
            v.trim()
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .trim_matches('"')
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_ascii_lowercase()
        })
        .unwrap_or_default()
}

fn decode_transfer_bytes(body: &[u8], encoding: &str) -> Vec<u8> {
    match encoding {
        "base64" => base64_decode_lenient(body),
        "quoted-printable" => decode_quoted_printable(body),
        // 7bit / 8bit / binary / unknown: pass through unchanged.
        _ => body.to_vec(),
    }
}

fn decode_transfer_text(
    headers: &BTreeMap<String, String>,
    body: &[u8],
    charset: Option<&str>,
) -> String {
    let encoding = transfer_encoding(headers);
    let bytes = decode_transfer_bytes(body, &encoding);
    decode_text(&bytes, charset)
}

/// Decode quoted-printable:
/// - `=XX` -> byte;
/// - `=\r\n` / `=\n` soft line break (line joined, no newline emitted);
/// - trailing literal spaces/tabs on a line are transport padding and are stripped
///   (encoded `=20` is preserved);
/// - hard line breaks are preserved as in the input;
/// - malformed `=` sequences are kept literally.
fn decode_quoted_printable(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let n = input.len();
    let mut i = 0usize;
    while i < n {
        let line_start = i;
        let mut line_end = i;
        while line_end < n && input[line_end] != b'\n' && input[line_end] != b'\r' {
            line_end += 1;
        }
        let mut content_end = line_end;
        while content_end > line_start
            && (input[content_end - 1] == b' ' || input[content_end - 1] == b'\t')
        {
            content_end -= 1;
        }
        let (line_break, next_i): (&[u8], usize) = if line_end >= n {
            (&[], n)
        } else if input[line_end] == b'\r' {
            if line_end + 1 < n && input[line_end + 1] == b'\n' {
                (&[b'\r', b'\n'], line_end + 2)
            } else {
                (&[b'\r'], line_end + 1)
            }
        } else {
            (&[b'\n'], line_end + 1)
        };

        let mut soft_break = false;
        let mut j = line_start;
        while j < content_end {
            let b = input[j];
            if b == b'=' {
                if j + 1 >= content_end {
                    // `=` at end of line: soft line break.
                    soft_break = true;
                    break;
                }
                let c1 = input[j + 1];
                if j + 2 < content_end {
                    if let (Some(h), Some(l)) = (hex_val(c1), hex_val(input[j + 2])) {
                        out.push((h << 4) | l);
                        j += 3;
                        continue;
                    }
                }
                // `=` followed only by padding whitespace: soft break (tolerant).
                if input[j + 1..content_end]
                    .iter()
                    .all(|c| *c == b' ' || *c == b'\t')
                {
                    soft_break = true;
                    break;
                }
                // Malformed `=`: keep it literally.
                out.push(b'=');
                j += 1;
            } else {
                out.push(b);
                j += 1;
            }
        }
        if !soft_break && !line_break.is_empty() {
            out.extend_from_slice(line_break);
        }
        i = next_i;
    }
    out
}

// ---------------------------------------------------------------------------
// Header value / content-type parameter parsing
// ---------------------------------------------------------------------------

/// Split a structured header value on `;` outside quoted strings.
fn split_semicolon(raw: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_quote = false;
    let mut escape = false;
    for ch in raw.chars() {
        if in_quote {
            cur.push(ch);
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_quote = false;
            }
        } else {
            match ch {
                ';' => out.push(std::mem::take(&mut cur)),
                '"' => {
                    in_quote = true;
                    cur.push(ch);
                }
                _ => cur.push(ch),
            }
        }
    }
    out.push(cur);
    out
}

/// Unquote an RFC 2045 quoted-string (outer double quotes already checked) and process
/// backslash escapes. Tolerant of a malformed trailing backslash.
fn unquote_param(raw: &str) -> String {
    let inner = raw.strip_prefix('"').unwrap_or(raw);
    let inner = inner.strip_suffix('"').unwrap_or(inner);
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some(next) => out.push(next),
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// Parse one `key=value` parameter segment. Returns `(lowercased key, unquoted value)`.
fn parse_param(seg: &str) -> Option<(String, String)> {
    let seg = seg.trim();
    if seg.is_empty() {
        return None;
    }
    let (k, v) = seg.split_once('=')?;
    let key = k.trim().to_ascii_lowercase();
    if key.is_empty() {
        return None;
    }
    let raw_val = v.trim();
    let val = if raw_val.len() >= 2 && raw_val.starts_with('"') && raw_val.ends_with('"') {
        unquote_param(raw_val)
    } else {
        raw_val.to_string()
    };
    Some((key, val))
}

/// Parse a structured header value (`text/plain; charset=utf-8`, `attachment; filename=...`)
/// into `(lowercased first token, params)`. Tolerates a missing `;` between the first
/// token and its first parameter (`text/plain charset=utf-8`).
fn parse_header_value(raw: &str) -> (String, Vec<(String, String)>) {
    let mut segments = split_semicolon(raw);
    let first_raw = if segments.is_empty() {
        String::new()
    } else {
        segments.remove(0)
    };
    let mut first = first_raw.trim().to_string();
    let mut params: Vec<(String, String)> = Vec::new(); // extra param from malformed first segment
    if let Some(ws) = first.find(char::is_whitespace) {
        let head = first[..ws].trim().to_string();
        let tail = first[ws..].trim().to_string();
        if !head.is_empty() && tail.contains('=') {
            first = head;
            if let Some((k, v)) = parse_param(&tail) {
                params.push((k, v));
            }
        }
    }
    for seg in segments {
        if let Some((k, v)) = parse_param(&seg) {
            params.push((k, v));
        }
    }
    (first, params)
}

#[derive(Debug, Clone)]
struct ContentType {
    mime: String,
    params: Vec<(String, String)>,
}

impl ContentType {
    fn param(&self, key: &str) -> Option<&str> {
        self.params
            .iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
}

fn parse_content_type(header: Option<&str>) -> ContentType {
    match header {
        None => ContentType {
            mime: "text/plain".to_string(),
            params: Vec::new(),
        },
        Some(raw) => {
            let (first, params) = parse_header_value(raw);
            let mime = if first.trim().is_empty() {
                "text/plain".to_string()
            } else {
                first.trim().to_ascii_lowercase()
            };
            ContentType { mime, params }
        }
    }
}

// ---------------------------------------------------------------------------
// RFC 2231 / filename decoding
// ---------------------------------------------------------------------------

fn percent_decode(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0usize;
    while i < input.len() {
        if input[i] == b'%' && i + 2 < input.len() {
            if let (Some(h), Some(l)) = (hex_val(input[i + 1]), hex_val(input[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(input[i]);
        i += 1;
    }
    out
}

/// Split an RFC 2231 extended value `charset'lang'encoded` into `(charset, encoded)`.
/// Tolerant of a missing language part or missing apostrophes.
fn split_charset_lang(raw: &str) -> (Option<String>, &str) {
    if let Some(p1) = raw.find('\'') {
        if let Some(p2_rel) = raw[p1 + 1..].find('\'') {
            let cs = raw[..p1].trim();
            let rest = &raw[p1 + 1 + p2_rel + 1..];
            let charset = if cs.is_empty() {
                None
            } else {
                Some(cs.to_string())
            };
            return (charset, rest);
        }
        let cs = raw[..p1].trim();
        let rest = &raw[p1 + 1..];
        let charset = if cs.is_empty() {
            None
        } else {
            Some(cs.to_string())
        };
        return (charset, rest);
    }
    (None, raw)
}

fn decode_rfc2231_single(raw: &str) -> String {
    let (charset, encoded) = split_charset_lang(raw.trim());
    let bytes = percent_decode(encoded.as_bytes());
    decode_text(&bytes, charset.as_deref()).trim().to_string()
}

/// Extract a filename from structured parameters, supporting:
/// - `filename="..."` (RFC 2047 encoded words decoded);
/// - `filename*=UTF-8''%E8%AE%B0%E5%BD%95.csv` (RFC 2231);
/// - `filename*0*`, `filename*1*`, ... continuation segments (RFC 2231).
///
/// Extended forms win over the plain parameter.
fn extract_filename(params: &[(String, String)], base: &str) -> Option<String> {
    let ext_key = format!("{base}*");

    // 1. Single extended parameter (`filename*=`).
    if let Some((_, v)) = params.iter().rev().find(|(k, _)| k == &ext_key) {
        let name = decode_rfc2231_single(v);
        if !name.is_empty() {
            return Some(name);
        }
    }

    // 2. Continuation segments (`filename*0*`, `filename*1`, ...), ordered by number.
    let mut pieces: Vec<(u32, bool, &str)> = Vec::new();
    for (k, v) in params {
        if let Some(rest) = k.strip_prefix(&ext_key) {
            let (num_part, starred) = match rest.strip_suffix('*') {
                Some(r) => (r, true),
                None => (rest, false),
            };
            if num_part.is_empty() || !num_part.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            if let Ok(num) = num_part.parse::<u32>() {
                pieces.push((num, starred, v.as_str()));
            }
        }
    }
    if !pieces.is_empty() {
        pieces.sort_by_key(|(num, _, _)| *num);
        let mut bytes: Vec<u8> = Vec::new();
        let mut charset: Option<String> = None;
        let mut first_starred_seen = false;
        for (_, starred, val) in &pieces {
            if *starred {
                if !first_starred_seen {
                    first_starred_seen = true;
                    let (cs, rest) = split_charset_lang(val);
                    charset = cs;
                    bytes.extend(percent_decode(rest.as_bytes()));
                } else {
                    bytes.extend(percent_decode(val.as_bytes()));
                }
            } else {
                bytes.extend_from_slice(val.as_bytes());
            }
        }
        let name = decode_text(&bytes, charset.as_deref()).trim().to_string();
        if !name.is_empty() {
            return Some(name);
        }
    }

    // 3. Plain parameter, RFC 2047 decoded.
    if let Some((_, v)) = params.iter().rev().find(|(k, _)| k == base) {
        let name = rfc2047_decode(v).trim().to_string();
        if !name.is_empty() {
            return Some(name);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Entity / multipart splitting
// ---------------------------------------------------------------------------

/// Split a raw entity into its header map and body. Message parts without any valid
/// header line (no colon) are treated as headerless bodies.
fn split_entity(raw: &[u8]) -> (BTreeMap<String, String>, &[u8]) {
    let (header_end, body_start) = find_header_end(raw);
    let map = parse_header_block(&raw[..header_end]);
    if map.is_empty() && header_end > 0 {
        // No parseable header lines: treat the whole input as body (malformed part).
        return (BTreeMap::new(), raw);
    }
    (map, &raw[body_start..])
}

fn trim_trailing_line_ws(mut b: &[u8]) -> &[u8] {
    while let Some((last, rest)) = b.split_last() {
        if *last == b' ' || *last == b'\t' {
            b = rest;
        } else {
            break;
        }
    }
    b
}

fn strip_one_trailing_line_ending(mut b: &[u8]) -> &[u8] {
    if b.ends_with(b"\r\n") {
        b = &b[..b.len() - 2];
    } else if b.ends_with(b"\n") || b.ends_with(b"\r") {
        b = &b[..b.len() - 1];
    }
    b
}

/// Return `(content_end, next_pos)` for the line starting at `pos`.
fn line_bounds(body: &[u8], pos: usize) -> (usize, usize) {
    let mut i = pos;
    while i < body.len() && body[i] != b'\n' && body[i] != b'\r' {
        i += 1;
    }
    let next = if i >= body.len() {
        body.len()
    } else if body[i] == b'\r' {
        if i + 1 < body.len() && body[i + 1] == b'\n' {
            i + 2
        } else {
            i + 1
        }
    } else {
        i + 1
    };
    (i, next)
}

/// Split a multipart body on `--boundary` delimiter lines. Returns raw part slices
/// (each still containing its own headers + blank line + body). Preamble and epilogue
/// are discarded. Tolerant of CRLF/LF/CR, missing closing delimiter and trailing
/// whitespace after the boundary.
fn split_multipart<'a>(body: &'a [u8], boundary: &str) -> Vec<&'a [u8]> {
    let mut parts: Vec<&'a [u8]> = Vec::new();
    if boundary.is_empty() {
        return parts;
    }
    let marker = format!("--{boundary}");
    let marker = marker.as_bytes();
    let mut cur_start: Option<usize> = None;
    let mut pos = 0usize;
    while pos <= body.len() {
        let (content_end, next) = line_bounds(body, pos);
        let line = &body[pos..content_end];
        if line.starts_with(marker) {
            let after = trim_trailing_line_ws(&line[marker.len()..]);
            if after == b"--" {
                // Closing delimiter: flush the current part and stop (epilogue ignored).
                if let Some(start) = cur_start.take() {
                    parts.push(strip_one_trailing_line_ending(&body[start..pos]));
                }
                return parts;
            } else if after.is_empty() {
                // Opening / inter-part delimiter.
                if let Some(start) = cur_start.take() {
                    parts.push(strip_one_trailing_line_ending(&body[start..pos]));
                }
                cur_start = Some(next);
            }
        }
        if next >= body.len() {
            break;
        }
        pos = next;
    }
    // Missing closing delimiter: the rest of the body is the last part.
    if let Some(start) = cur_start.take() {
        parts.push(strip_one_trailing_line_ending(&body[start..]));
    }
    parts
}

// ---------------------------------------------------------------------------
// Leaf classification and collection
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct Collector {
    plain: Vec<String>,
    html: Vec<String>,
    attachments: Vec<MailAttachment>,
}

fn choose_body_text(plain: Vec<String>, html: Vec<String>) -> Option<String> {
    if let Some(p) = plain.into_iter().find(|s| !s.trim().is_empty()) {
        return Some(p);
    }
    for h in html {
        let text = html_to_text(&h);
        if !text.trim().is_empty() {
            return Some(text);
        }
    }
    None
}

fn looks_like_html(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    lower.contains("<html")
        || lower.contains("<body")
        || lower.contains("<!doctype html")
        || lower.contains("<div")
        || lower.contains("<p>")
        || lower.contains("<p ")
        || lower.contains("<br")
}

fn walk_entity(
    headers: &BTreeMap<String, String>,
    body: &[u8],
    depth: usize,
    collector: &mut Collector,
) {
    let ct = parse_content_type(headers.get("content-type").map(String::as_str));
    if ct.mime.starts_with("multipart/") && depth < MAX_MIME_DEPTH {
        let boundary = ct.param("boundary").map(str::trim).unwrap_or("");
        if !boundary.is_empty() {
            let parts = split_multipart(body, boundary);
            if !parts.is_empty() {
                for part in parts {
                    let (part_headers, part_body) = split_entity(part);
                    walk_entity(&part_headers, part_body, depth + 1, collector);
                }
                return;
            }
        }
        // Malformed multipart (no boundary or no delimiters found): treat the body as
        // one text part rather than losing it.
        let charset = ct.param("charset");
        let text = decode_transfer_text(headers, body, charset);
        if !text.trim().is_empty() {
            if looks_like_html(&text) {
                collector.html.push(text);
            } else {
                collector.plain.push(text);
            }
        }
        return;
    }
    handle_leaf(headers, &ct, body, collector);
}

fn handle_leaf(
    headers: &BTreeMap<String, String>,
    ct: &ContentType,
    body: &[u8],
    collector: &mut Collector,
) {
    let encoding = transfer_encoding(headers);
    let bytes = decode_transfer_bytes(body, &encoding);
    let charset = ct
        .param("charset")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase());

    let (disp_kind, disp_params) = match headers.get("content-disposition") {
        Some(raw) => {
            let (kind, params) = parse_header_value(raw);
            (kind.trim().to_ascii_lowercase(), params)
        }
        None => (String::new(), Vec::new()),
    };
    let mut filename = extract_filename(&disp_params, "filename");
    if filename.is_none() {
        filename = extract_filename(&ct.params, "name");
    }

    let is_plain = ct.mime == "text/plain";
    let is_html = ct.mime == "text/html";
    let is_attachment = disp_kind == "attachment" || filename.is_some() || !(is_plain || is_html);

    if is_attachment {
        collector.attachments.push(MailAttachment {
            file_name: filename.unwrap_or_default(),
            mime: ct.mime.clone(),
            charset,
            data: bytes,
        });
        return;
    }

    // Inline text/plain or text/html without a filename: body candidate.
    let text = decode_text(&bytes, charset.as_deref());
    if text.trim().is_empty() {
        return;
    }
    if is_html {
        collector.html.push(text);
    } else {
        collector.plain.push(text);
    }
}

// ---------------------------------------------------------------------------
// HTML -> plain text fallback
// ---------------------------------------------------------------------------

/// Convert a simple HTML body to plain text:
/// - removes `<script>`, `<style>`, `<head>` blocks and HTML comments;
/// - turns `br`, `p`, `div`, `tr`, `li`, headings and other block tags into newlines;
/// - separates table cells with a space;
/// - strips all remaining tags;
/// - decodes `&nbsp; &amp; &lt; &gt; &quot; &#39;` plus decimal/hex numeric entities.
fn html_to_text(html: &str) -> String {
    let cleaned = remove_html_block(html, "script");
    let cleaned = remove_html_block(&cleaned, "style");
    let cleaned = remove_html_block(&cleaned, "head");
    let cleaned = remove_html_comments(&cleaned);

    let mut out = String::with_capacity(cleaned.len());
    let bytes = cleaned.as_bytes();
    let mut i = 0usize;
    while i < cleaned.len() {
        if bytes[i] == b'<' {
            if let Some(rel) = cleaned[i + 1..].find('>') {
                let tag_end = i + 1 + rel;
                let tag = &cleaned[i + 1..tag_end];
                handle_html_tag(tag, &mut out);
                i = tag_end + 1;
                continue;
            }
            // Unclosed `<`: keep the remainder as text.
            append_html_text(&cleaned[i..], &mut out);
            break;
        }
        let next = cleaned[i..]
            .find('<')
            .map(|p| i + p)
            .unwrap_or(cleaned.len());
        append_html_text(&cleaned[i..next], &mut out);
        i = next;
    }
    cleanup_html_text(&out)
}

fn remove_html_comments(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut pos = 0usize;
    while let Some(rel) = html[pos..].find("<!--") {
        let start = pos + rel;
        out.push_str(&html[pos..start]);
        match html[start + 4..].find("-->") {
            Some(end_rel) => pos = start + 4 + end_rel + 3,
            None => {
                pos = html.len();
                break;
            }
        }
    }
    if pos < html.len() {
        out.push_str(&html[pos..]);
    }
    out
}

/// Remove `<tag ...>...</tag>` blocks (case-insensitive). For `head`, an unclosed
/// opening tag only removes the tag itself (to avoid swallowing `<body>`).
fn remove_html_block(html: &str, tag: &str) -> String {
    // `to_ascii_lowercase` only maps ASCII bytes, so byte offsets stay valid in `html`.
    let lower = html.to_ascii_lowercase();
    let open = format!("<{tag}");
    let close = format!("</{tag}");
    let mut out = String::with_capacity(html.len());
    let mut pos = 0usize;
    loop {
        let Some(rel) = lower[pos..].find(&open) else {
            out.push_str(&html[pos..]);
            break;
        };
        let start = pos + rel;
        let after_name = start + open.len();
        let boundary_ok = match lower[after_name..].chars().next() {
            None => true,
            Some(c) => c.is_ascii_whitespace() || c == '>' || c == '/',
        };
        if !boundary_ok {
            out.push_str(&html[pos..after_name]);
            pos = after_name;
            continue;
        }
        out.push_str(&html[pos..start]);
        let Some(gt_rel) = lower[after_name..].find('>') else {
            // Unclosed opening tag: drop the rest (its content is script/style/head data).
            return out;
        };
        let open_end = after_name + gt_rel + 1;

        // Find the matching closing tag (with a valid boundary after the tag name).
        let mut search = open_end;
        let mut close_start: Option<usize> = None;
        while let Some(rel_c) = lower[search..].find(&close) {
            let cstart = search + rel_c;
            let cafter = cstart + close.len();
            let close_boundary_ok = match lower[cafter..].chars().next() {
                None => false,
                Some(c) => c.is_ascii_whitespace() || c == '>',
            };
            if close_boundary_ok {
                close_start = Some(cstart);
                break;
            }
            search = cafter;
        }
        if let Some(cstart) = close_start {
            let cafter = cstart + close.len();
            if let Some(gt_rel2) = lower[cafter..].find('>') {
                pos = cafter + gt_rel2 + 1;
                continue;
            }
        }
        if tag == "head" {
            // Do not swallow the whole message if `</head>` is missing.
            pos = open_end;
            continue;
        }
        return out;
    }
    out
}

fn is_block_tag(name: &str) -> bool {
    matches!(
        name,
        "br" | "p"
            | "div"
            | "tr"
            | "li"
            | "ul"
            | "ol"
            | "dl"
            | "dt"
            | "dd"
            | "table"
            | "thead"
            | "tbody"
            | "tfoot"
            | "blockquote"
            | "pre"
            | "hr"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "section"
            | "article"
            | "header"
            | "footer"
            | "main"
            | "nav"
            | "aside"
            | "figure"
            | "figcaption"
            | "center"
            | "form"
            | "fieldset"
            | "address"
            | "details"
            | "summary"
            | "title"
            | "html"
            | "body"
    )
}

fn push_block_break(out: &mut String) {
    while out.ends_with(' ') {
        out.pop();
    }
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
}

fn handle_html_tag(tag: &str, out: &mut String) {
    let lower = tag.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return;
    }
    let body = lower.trim_start_matches('/').trim_start();
    let name: String = body
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric())
        .collect();
    if name.is_empty() {
        return;
    }
    if is_block_tag(&name) {
        push_block_break(out);
    } else if matches!(name.as_str(), "td" | "th") {
        if !out.is_empty() && !out.ends_with('\n') && !out.ends_with(' ') {
            out.push(' ');
        }
    }
    // All other (inline / unknown) tags are simply dropped.
}

fn append_html_text(raw: &str, out: &mut String) {
    let decoded = decode_html_entities(raw);
    let mut last_ws = out.is_empty() || out.ends_with(' ') || out.ends_with('\n');
    for ch in decoded.chars() {
        if ch == '\u{00A0}' || ch.is_whitespace() {
            if !last_ws {
                out.push(' ');
                last_ws = true;
            }
        } else {
            out.push(ch);
            last_ws = false;
        }
    }
}

fn cleanup_html_text(raw: &str) -> String {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines: Vec<&str> = Vec::new();
    for line in normalized.split('\n') {
        let t = line.trim();
        if !t.is_empty() {
            lines.push(t);
        }
    }
    lines.join("\n")
}

fn decode_html_entities(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    while i < raw.len() {
        if bytes[i] == b'&' {
            if let Some((decoded, end)) = parse_html_entity(raw, i) {
                out.push_str(&decoded);
                i = end;
                continue;
            }
            out.push('&');
            i += 1;
            continue;
        }
        let ch = raw[i..].chars().next().unwrap_or('&');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Parse an HTML entity at `start` (points at `&`). Returns `(replacement, end_offset)`.
/// Unrecognized entities return `None` so they are kept literally.
fn parse_html_entity(s: &str, start: usize) -> Option<(String, usize)> {
    let bytes = s.as_bytes();
    let limit = (start + 17).min(s.len());
    let mut semi: Option<usize> = None;
    let mut j = start + 1;
    while j < limit {
        match bytes[j] {
            b';' => {
                semi = Some(j);
                break;
            }
            b'&' | b'<' => break,
            _ => j += 1,
        }
    }
    let semi = semi?;
    let body = &s[start + 1..semi];
    if body.is_empty() {
        return None;
    }
    if let Some(num) = body.strip_prefix('#') {
        let (digits, radix) =
            if let Some(hex) = num.strip_prefix('x').or_else(|| num.strip_prefix('X')) {
                (hex, 16u32)
            } else {
                (num, 10u32)
            };
        if digits.is_empty() || digits.len() > 8 {
            return None;
        }
        if !digits.chars().all(|c| c.is_digit(radix)) {
            return None;
        }
        let code = u32::from_str_radix(digits, radix).ok()?;
        if code == 0 {
            return None;
        }
        let ch = char::from_u32(code)?;
        return Some((ch.to_string(), semi + 1));
    }
    let decoded = match body.to_ascii_lowercase().as_str() {
        "nbsp" => "\u{00A0}",
        "amp" => "&",
        "lt" => "<",
        "gt" => ">",
        "quot" => "\"",
        "apos" => "'",
        "mdash" => "\u{2014}",
        "ndash" => "\u{2013}",
        "hellip" => "\u{2026}",
        "copy" => "\u{00A9}",
        "reg" => "\u{00AE}",
        "trade" => "\u{2122}",
        "laquo" => "\u{00AB}",
        "raquo" => "\u{00BB}",
        "middot" => "\u{00B7}",
        "bull" => "\u{2022}",
        "times" => "\u{00D7}",
        "divide" => "\u{00F7}",
        "euro" => "\u{20AC}",
        "pound" => "\u{00A3}",
        "yen" => "\u{00A5}",
        "deg" => "\u{00B0}",
        "lsquo" => "\u{2018}",
        "rsquo" => "\u{2019}",
        "ldquo" => "\u{201C}",
        "rdquo" => "\u{201D}",
        "ensp" | "emsp" | "thinsp" => " ",
        _ => return None,
    };
    Some((decoded.to_string(), semi + 1))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn multipart(boundary: &str, parts: &[&str]) -> String {
        let mut out = String::new();
        for p in parts {
            out.push_str("--");
            out.push_str(boundary);
            out.push_str("\r\n");
            out.push_str(p);
            out.push_str("\r\n");
        }
        out.push_str("--");
        out.push_str(boundary);
        out.push_str("--\r\n");
        out
    }

    // ----- RFC 2047 -----

    #[test]
    fn rfc2047_utf8_base64_q_and_adjacent_words() {
        assert_eq!(rfc2047_decode("=?UTF-8?B?5rWL6K+V?="), "测试");
        assert_eq!(rfc2047_decode("=?utf-8?b?5rWL6K+V?="), "测试");
        assert_eq!(rfc2047_decode("=?UTF-8?Q?=E6=B5=8B=E8=AF=95?="), "测试");
        assert_eq!(rfc2047_decode("=?UTF-8?Q?Hello_World?="), "Hello World");
        // Whitespace between adjacent encoded words is dropped.
        assert_eq!(
            rfc2047_decode("=?UTF-8?B?5rWL?=   =?UTF-8?B?6K+V?="),
            "测试"
        );
        // Mixed plain text keeps whitespace around the encoded words.
        assert_eq!(
            rfc2047_decode("Re: =?UTF-8?B?5rWL6K+V?= please"),
            "Re: 测试 please"
        );
        assert_eq!(
            rfc2047_decode("prefix =?UTF-8?B?5rWL?= =?UTF-8?B?6K+V?= suffix"),
            "prefix 测试 suffix"
        );
    }

    #[test]
    fn rfc2047_gbk_and_legacy_charsets() {
        // "日常卡" in GBK: C8 D5 B3 A3 BF A8.
        let gbk_b64 = "=?GBK?B?yNWzo7+o?=";
        #[cfg(windows)]
        assert_eq!(rfc2047_decode(gbk_b64), "日常卡");
        #[cfg(not(windows))]
        assert!(!rfc2047_decode(gbk_b64).is_empty());
        // Q-encoded GBK: "日常卡" -> =C8=D5=B3=A3=BF=A8.
        #[cfg(windows)]
        assert_eq!(rfc2047_decode("=?gb2312?Q?=C8=D5=B3=A3=BF=A8?="), "日常卡");
        // Big5 "測試" = B4 FA B8 D5.
        #[cfg(windows)]
        assert_eq!(rfc2047_decode("=?Big5?B?tPq41Q==?="), "測試");
    }

    #[test]
    fn rfc2047_malformed_is_kept_literal() {
        assert_eq!(rfc2047_decode("=?UTF-8?X?abc?="), "=?UTF-8?X?abc?=");
        assert_eq!(rfc2047_decode("=?UTF-8?B?!!!?="), "=?UTF-8?B?!!!?=");
        assert_eq!(
            rfc2047_decode("no encoded words =? broken"),
            "no encoded words =? broken"
        );
        assert_eq!(rfc2047_decode("plain text"), "plain text");
        assert_eq!(rfc2047_decode(""), "");
        // Unknown charset degrades to lossy UTF-8 rather than panicking.
        assert_eq!(rfc2047_decode("=?x-unknown?B?5rWL6K+V?="), "测试");
    }

    // ----- charset decoding -----

    #[test]
    fn decode_text_bom_utf8_and_lossy() {
        assert_eq!(decode_text(b"\xEF\xBB\xBFhello", Some("utf-8")), "hello");
        assert_eq!(decode_text(b"\xEF\xBB\xBFhello", None), "hello");
        assert_eq!(decode_text(b"hello", Some("utf-8")), "hello");
        assert_eq!(decode_text(b"hello", Some("us-ascii")), "hello");
        // Invalid UTF-8 is replaced, never panics.
        let lossy = decode_text(&[0xFF, 0xFE, 0x41], Some("utf-8"));
        assert!(lossy.contains('A'));
        assert_eq!(decode_text(b"", Some("utf-8")), "");
        assert_eq!(decode_text(b"abc", Some("x-made-up")), "abc");
    }

    #[test]
    fn decode_text_latin1_and_cp1252() {
        assert_eq!(decode_text(&[0xE9], Some("iso-8859-1")), "é");
        assert_eq!(decode_text(&[0xE9], Some("latin1")), "é");
        assert_eq!(decode_text(&[0x80], Some("iso-8859-1")), "\u{0080}");
        assert_eq!(decode_text(&[0x80], Some("windows-1252")), "€");
        assert_eq!(decode_text(&[0x93, 0x94], Some("cp1252")), "“”");
    }

    #[cfg(windows)]
    #[test]
    fn decode_text_gbk_big5_on_windows() {
        assert_eq!(
            decode_text(&[0xC8, 0xD5, 0xB3, 0xA3, 0xBF, 0xA8], Some("gbk")),
            "日常卡"
        );
        assert_eq!(
            decode_text(&[0xC8, 0xD5, 0xB3, 0xA3, 0xBF, 0xA8], Some("GB2312")),
            "日常卡"
        );
        assert_eq!(
            decode_text(&[0xC8, 0xD5, 0xB3, 0xA3, 0xBF, 0xA8], Some("gb18030")),
            "日常卡"
        );
        assert_eq!(
            decode_text(&[0xC8, 0xD5, 0xB3, 0xA3, 0xBF, 0xA8], Some("x-gbk")),
            "日常卡"
        );
        // "記錄.csv" in GBK.
        assert_eq!(
            decode_text(
                &[0xBC, 0xC7, 0xC2, 0xBC, b'.', b'c', b's', b'v'],
                Some("gbk")
            ),
            "记录.csv"
        );
        // Big5 "測試" = B4 FA B8 D5.
        assert_eq!(decode_text(&[0xB4, 0xFA, 0xB8, 0xD5], Some("big5")), "測試");
        assert_eq!(
            decode_text(&[0xB4, 0xFA, 0xB8, 0xD5], Some("cp950")),
            "測試"
        );
        // BOM + GBK.
        assert_eq!(
            decode_text(
                &[0xEF, 0xBB, 0xBF, 0xC8, 0xD5, 0xB3, 0xA3, 0xBF, 0xA8],
                Some("gbk")
            ),
            "日常卡"
        );
    }

    // ----- header parsing -----

    #[test]
    fn parse_headers_header_only_and_full() {
        let header_only = concat!(
            "From: \"Zhang San\" <Zhang@Example.COM>\r\n",
            "Subject: =?UTF-8?B?5rWL6K+V?=\r\n",
            "Date: Tue, 01 Jul 2025 10:00:00 +0800\r\n",
            "Message-ID: <ABC@Example.COM>\r\n",
            "Auto-Submitted: no\r\n",
            "X-Other: keep me\r\n"
        );
        let h = parse_headers(header_only.as_bytes()).unwrap();
        assert_eq!(h.from_addr, "zhang@example.com");
        assert_eq!(h.from_raw, "\"Zhang San\" <Zhang@Example.COM>");
        assert_eq!(h.subject, "测试");
        assert_eq!(h.message_id.as_deref(), Some("ABC@Example.COM"));
        assert!(h.sent_at.is_some());
        assert!(!h.auto_submitted);
        assert_eq!(
            h.headers.get("x-other").map(String::as_str),
            Some("keep me")
        );
        // headers keep the raw (not RFC 2047 decoded) subject.
        assert_eq!(
            h.headers.get("subject").map(String::as_str),
            Some("=?UTF-8?B?5rWL6K+V?=")
        );

        // Full message: body must not leak into headers, and header parsing stops at the blank line.
        let full = format!("{header_only}\r\nBody: not a header\r\n");
        let h2 = parse_headers(full.as_bytes()).unwrap();
        assert!(h2.headers.get("body").is_none());
        assert_eq!(h2.subject, "测试");
    }

    #[test]
    fn parse_headers_lf_folding_and_last_wins() {
        let raw = "subject: =?UTF-8?B?5rWL?=\n\t=?UTF-8?B?6K+V?=\nX-Test: first\nX-Test: second\nfrom: alice@example.com (Alice)\n\nbody\n";
        let h = parse_headers(raw.as_bytes()).unwrap();
        assert_eq!(h.subject, "测试");
        assert_eq!(h.headers.get("x-test").map(String::as_str), Some("second"));
        assert_eq!(h.from_addr, "alice@example.com");
        // Folding on a plain value joins with one space.
        let raw2 = "Subject: hello\r\n   world\r\n  again\r\n\r\n";
        let h2 = parse_headers(raw2.as_bytes()).unwrap();
        assert_eq!(h2.subject, "hello world again");
    }

    #[test]
    fn parse_headers_from_variants() {
        let cases = [
            ("Alice <ALICE@Example.com>", "alice@example.com"),
            (
                "\"Doe, John\" <john@example.com>, jane@example.com",
                "john@example.com",
            ),
            (
                "alice@example.com, Bob <bob@example.com>",
                "alice@example.com",
            ),
            (
                "\"Doe, John\" john@example.com, Bob <bob@example.com>",
                "john@example.com",
            ),
            (
                "group: alice@example.com, bob@example.com;",
                "alice@example.com",
            ),
            ("Alice <not-an-address>, bob@example.com", "bob@example.com"),
            // Angle brackets that are only part of a quoted display name are not an address.
            ("\"Bob <bob@example.com>\"", ""),
            ("alice@example.com (Alice)", "alice@example.com"),
            ("=(comment) alice@example.com", "alice@example.com"),
            (
                "=?UTF-8?B?5byg5LiJ?= <zhang@example.com>",
                "zhang@example.com",
            ),
            ("<bob@example.com>", "bob@example.com"),
            ("Bob <bob@example.com> (Boss)", "bob@example.com"),
            ("mailto:carol@example.com", "carol@example.com"),
            ("\"carol@example.com\"", "carol@example.com"),
            ("undisclosed-recipients:;", ""),
            ("just a name", ""),
            ("", ""),
        ];
        for (from, expected) in cases {
            let raw = format!("From: {from}\r\n\r\n");
            let h = parse_headers(raw.as_bytes()).unwrap();
            assert_eq!(h.from_addr, expected, "From: {from}");
            assert_eq!(h.from_raw, from, "from_raw for {from}");
        }
    }

    #[test]
    fn parse_headers_message_id_and_auto_submitted() {
        let mid = |v: &str| {
            let raw = format!("Message-ID: {v}\r\n\r\n");
            parse_headers(raw.as_bytes()).unwrap().message_id
        };
        assert_eq!(mid("<abc@Def.COM>").as_deref(), Some("abc@Def.COM"));
        assert_eq!(mid("  <abc@def>  ").as_deref(), Some("abc@def"));
        assert_eq!(mid("abc@def").as_deref(), Some("abc@def"));
        assert_eq!(mid("(comment) <id@host>"), Some("id@host".to_string()));
        assert_eq!(mid("<>"), None);
        assert_eq!(mid("   "), None);

        let auto = |extra: &str| {
            let raw = format!("Subject: x\r\n{extra}\r\n");
            parse_headers(raw.as_bytes()).unwrap().auto_submitted
        };
        assert!(!auto("Auto-Submitted: no"));
        assert!(!auto("Auto-Submitted: NO"));
        assert!(!auto("Auto-Submitted: no (normal)"));
        assert!(!auto(""));
        assert!(auto("Auto-Submitted: auto-replied"));
        assert!(auto("Auto-Submitted: auto-generated"));
        assert!(auto("X-Autoreply: yes"));
        assert!(auto("X-Autorespond: yes"));
        assert!(auto("Precedence: bulk"));
        assert!(auto("Precedence: bulk (comment)"));
        assert!(auto("Precedence: junk"));
        assert!(auto("Precedence: list"));
        assert!(auto("Precedence: auto_reply"));
        assert!(!auto("Precedence: normal"));
        // Auto-Submitted: no with other auto headers still counts as automatic.
        assert!(auto("Auto-Submitted: no\r\nX-Autoreply: yes"));
    }

    #[test]
    fn parse_headers_unfolded_raw_and_multiple_values() {
        let raw = "From: a@example.com\r\nSubject: first\r\nSubject: second\r\n\r\n";
        let h = parse_headers(raw.as_bytes()).unwrap();
        assert_eq!(h.subject, "second");
        assert_eq!(h.from_addr, "a@example.com");
    }

    #[test]
    fn utf8_bom_at_message_start_is_ignored() {
        let raw = b"\xEF\xBB\xBFSubject: hi\r\nFrom: a@example.com\r\n\r\nbody";
        let h = parse_headers(raw).unwrap();
        assert_eq!(h.subject, "hi");
        assert_eq!(h.from_addr, "a@example.com");
        let mail = parse_message(raw).unwrap();
        assert_eq!(mail.headers.subject, "hi");
        assert_eq!(mail.body_text.as_deref(), Some("body"));
        // A BOM directly on the subject value is stripped too.
        let raw = b"Subject: \xEF\xBB\xBFhi\r\n\r\n";
        let h = parse_headers(raw).unwrap();
        assert_eq!(h.subject, "hi");
    }

    #[cfg(windows)]
    #[test]
    fn parse_headers_raw_gbk_subject_fallback() {
        // Raw (non RFC 2047) GBK bytes for "日常卡".
        let mut raw: Vec<u8> = b"Subject: ".to_vec();
        raw.extend_from_slice(&[0xC8, 0xD5, 0xB3, 0xA3, 0xBF, 0xA8]);
        raw.extend_from_slice(b"\r\nFrom: a@example.com\r\n\r\n");
        let h = parse_headers(&raw).unwrap();
        assert_eq!(h.subject, "日常卡");
    }

    // ----- date parsing -----

    fn expected_local_rfc2822(s: &str) -> String {
        let dt = DateTime::parse_from_rfc2822(s).expect("test fixture must be valid RFC 2822");
        dt.with_timezone(&Local)
            .format("%Y-%m-%dT%H:%M:%S")
            .to_string()
    }

    #[test]
    fn date_parsing_tolerant() {
        let parse = |d: &str| {
            let raw = format!("Date: {d}\r\n\r\n");
            parse_headers(raw.as_bytes()).unwrap().sent_at
        };
        assert_eq!(
            parse("Tue, 01 Jul 2025 10:00:00 +0800"),
            Some(expected_local_rfc2822("Tue, 01 Jul 2025 10:00:00 +0800"))
        );
        assert_eq!(
            parse("Tue, 01 Jul 2025 10:00:00 +0800 (CST)"),
            Some(expected_local_rfc2822("Tue, 01 Jul 2025 10:00:00 +0800"))
        );
        // Single-digit day and no weekday.
        assert_eq!(
            parse("1 Jul 2025 10:00:00 +0800"),
            Some(expected_local_rfc2822("Tue, 01 Jul 2025 10:00:00 +0800"))
        );
        // Colon offset.
        assert_eq!(
            parse("Tue, 01 Jul 2025 10:00:00 +08:00"),
            Some(expected_local_rfc2822("Tue, 01 Jul 2025 10:00:00 +0800"))
        );
        // GMT / UT named zones.
        let expected_gmt = chrono::Utc
            .with_ymd_and_hms(2025, 7, 1, 10, 0, 0)
            .single()
            .unwrap()
            .with_timezone(&Local)
            .format("%Y-%m-%dT%H:%M:%S")
            .to_string();
        assert_eq!(
            parse("Tue, 01 Jul 2025 10:00:00 GMT"),
            Some(expected_gmt.clone())
        );
        assert_eq!(parse("Tue, 01 Jul 2025 10:00:00 UT"), Some(expected_gmt));
        // Obsolete US zone: EST = -0500.
        assert_eq!(
            parse("Tue, 01 Jul 2025 10:00:00 EST"),
            Some(expected_local_rfc2822("Tue, 01 Jul 2025 10:00:00 -0500"))
        );
        // ctime-like layout.
        assert_eq!(
            parse("Tue Jul 01 10:00:00 2025 +0800"),
            Some(expected_local_rfc2822("Tue, 01 Jul 2025 10:00:00 +0800"))
        );
        // Missing seconds.
        assert_eq!(
            parse("Tue, 01 Jul 2025 10:00 +0800"),
            Some(expected_local_rfc2822("Tue, 01 Jul 2025 10:00:00 +0800"))
        );
        // -0000 means UTC.
        assert_eq!(
            parse("Tue, 01 Jul 2025 10:00:00 -0000"),
            Some(expected_local_rfc2822("Tue, 01 Jul 2025 10:00:00 +0000"))
        );
        // A floating date without any zone is interpreted as local time.
        let expected_floating = Local
            .with_ymd_and_hms(2025, 7, 1, 10, 0, 0)
            .single()
            .expect("local 2025-07-01 10:00 must exist")
            .format("%Y-%m-%dT%H:%M:%S")
            .to_string();
        assert_eq!(parse("Tue, 01 Jul 2025 10:00:00"), Some(expected_floating));
        // Invalid dates -> None, never a panic.
        assert_eq!(parse("not a date"), None);
        assert_eq!(parse("Tue, 32 Jul 2025 10:00:00 +0800"), None);
        assert_eq!(parse(""), None);
    }

    // ----- transfer encodings -----

    #[test]
    fn base64_lenient_cases() {
        assert_eq!(base64_decode_lenient(b"5rWL6K+V"), "测试".as_bytes());
        // Whitespace / CRLF inside base64.
        assert_eq!(
            base64_decode_lenient(b"5rWL\r\n  6K+V\r\n"),
            "测试".as_bytes()
        );
        // Missing padding.
        assert_eq!(base64_decode_lenient(b"YQ"), b"a");
        assert_eq!(base64_decode_lenient(b"YWI"), b"ab");
        // Illegal characters are ignored.
        assert_eq!(base64_decode_lenient(b"Y!Q= ="), b"a");
        assert_eq!(base64_decode_lenient(b"!!!!"), b"");
        assert_eq!(base64_decode_lenient(b""), b"");
        // Non-standard / URL-safe characters are ignored like any other junk.
        assert_eq!(base64_decode_lenient(b"YWJj-_"), b"abc");
        assert_eq!(base64_decode_lenient(b"-_8"), b"");
    }

    #[test]
    fn quoted_printable_cases() {
        assert_eq!(decode_quoted_printable(b"hello=20world"), b"hello world");
        assert_eq!(
            decode_quoted_printable(b"=E4=B8=AD=E6=96=87"),
            "中文".as_bytes()
        );
        // Soft line breaks join lines; hard line breaks are preserved.
        assert_eq!(
            decode_quoted_printable(b"first=\r\nsecond\r\nthird"),
            b"firstsecond\r\nthird"
        );
        assert_eq!(decode_quoted_printable(b"a=\nb"), b"ab");
        // Trailing literal whitespace is transport padding; encoded =20 survives.
        assert_eq!(decode_quoted_printable(b"trail   \r\n"), b"trail\r\n");
        assert_eq!(decode_quoted_printable(b"keep=20\r\n"), b"keep \r\n");
        // = at EOF.
        assert_eq!(decode_quoted_printable(b"abc="), b"abc");
        // Invalid sequences stay literal.
        assert_eq!(decode_quoted_printable(b"a=ZZb"), b"a=ZZb");
        assert_eq!(decode_quoted_printable(b"100%=done"), b"100%=done");
    }

    // ----- parse_message: bodies -----

    #[test]
    fn parse_simple_plain_message() {
        let raw = concat!(
            "From: Alice <alice@example.com>\r\n",
            "To: bob@example.com\r\n",
            "Subject: =?UTF-8?B?5rWL6K+V?=\r\n",
            "Date: Tue, 01 Jul 2025 10:00:00 +0800\r\n",
            "Message-ID: <m1@example.com>\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "Content-Transfer-Encoding: 8bit\r\n",
            "\r\n",
            "35 午饭\r\n18 咖啡 | 便利店\r\n"
        );
        let mail = parse_message(raw.as_bytes()).unwrap();
        assert_eq!(mail.headers.subject, "测试");
        assert_eq!(mail.headers.from_addr, "alice@example.com");
        assert_eq!(
            mail.body_text.as_deref(),
            Some("35 午饭\r\n18 咖啡 | 便利店\r\n")
        );
        assert!(mail.attachments.is_empty());
    }

    #[test]
    fn parse_base64_plain_body() {
        // "35 午饭\n18 咖啡 | 便利店\n" in UTF-8, base64 with folding and missing padding.
        let b64 = "MzUg5Y2I6aWtCjE4IOWSluWVoSB8IOS+v+WIqeW6lwo=";
        let folded = format!("{}\r\n{}\r\n", &b64[..16], &b64[16..]);
        let raw = format!(
            "Subject: [BF1] spot\r\nContent-Type: text/plain; charset=UTF-8\r\nContent-Transfer-Encoding: base64\r\n\r\n{folded}"
        );
        let mail = parse_message(raw.as_bytes()).unwrap();
        assert_eq!(
            mail.body_text.as_deref(),
            Some("35 午饭\n18 咖啡 | 便利店\n")
        );

        // Missing padding tolerated: "abc" -> YWJj, "a" -> YQ (no padding).
        let raw2 = "Subject: x\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\nYQ";
        let mail2 = parse_message(raw2.as_bytes()).unwrap();
        assert_eq!(mail2.body_text.as_deref(), Some("a"));
    }

    #[test]
    fn parse_quoted_printable_body() {
        let raw = concat!(
            "Subject: x\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "Content-Transfer-Encoding: quoted-printable\r\n",
            "\r\n",
            "35 =E5=8D=88=E9=A5=AD=\r\n",
            " 18 =E5=92=96=E5=95=A1 | =E4=BE=BF=E5=88=A9=E5=BA=97   \r\n"
        );
        let mail = parse_message(raw.as_bytes()).unwrap();
        assert_eq!(
            mail.body_text.as_deref(),
            Some("35 午饭 18 咖啡 | 便利店\r\n")
        );
    }

    #[cfg(windows)]
    #[test]
    fn parse_gbk_body() {
        let mut raw: Vec<u8> = b"Subject: =?GBK?B?yNWzo7+o?=\r\nContent-Type: text/plain; charset=gbk\r\nContent-Transfer-Encoding: 8bit\r\n\r\n".to_vec();
        raw.extend_from_slice(b"35 ");
        raw.extend_from_slice(&[0xC8, 0xD5, 0xB3, 0xA3, 0xBF, 0xA8]); // 日常卡
        raw.extend_from_slice(b"\r\n");
        let mail = parse_message(&raw).unwrap();
        assert_eq!(mail.headers.subject, "日常卡");
        assert_eq!(mail.body_text.as_deref(), Some("35 日常卡\r\n"));
    }

    #[test]
    fn multipart_alternative_prefers_plain_even_when_html_comes_first() {
        let plain = "Content-Type: text/plain; charset=utf-8\r\n\r\n35 午饭\r\n";
        let html = "Content-Type: text/html; charset=utf-8\r\n\r\n<p>35 午饭</p>";
        for parts in [[plain, html], [html, plain]] {
            let body = multipart("alt-bound", &parts);
            let raw = format!(
                "Subject: [BF1] spot\r\nMIME-Version: 1.0\r\nContent-Type: multipart/alternative; boundary=\"alt-bound\"\r\n\r\n{body}"
            );
            let mail = parse_message(raw.as_bytes()).unwrap();
            assert_eq!(mail.body_text.as_deref(), Some("35 午饭\r\n"));
            assert!(
                mail.attachments.is_empty(),
                "html must not become an attachment"
            );
        }
    }

    #[test]
    fn multipart_alternative_falls_back_to_html_when_plain_empty() {
        let plain = "Content-Type: text/plain; charset=utf-8\r\n\r\n   \r\n";
        let html =
            "Content-Type: text/html; charset=utf-8\r\n\r\n<div>35 午饭</div><div>18 咖啡</div>";
        let body = multipart("b1", &[html, plain]);
        let raw = format!(
            "Subject: [BF1] spot\r\nContent-Type: multipart/alternative; boundary=b1\r\n\r\n{body}"
        );
        let mail = parse_message(raw.as_bytes()).unwrap();
        assert_eq!(mail.body_text.as_deref(), Some("35 午饭\n18 咖啡"));
        assert!(mail.attachments.is_empty());
    }

    #[test]
    fn html_fallback_conversion() {
        let html = concat!(
            "<html><head><title>T</title>",
            "<style>p { color: red; }</style>",
            "<script>alert('xss');</script>",
            "</head><body>",
            "<p>第一段&nbsp;&amp;&nbsp;内容</p>",
            "<div>第二行<br>换行</div>",
            "<ul><li>菜品 &#20013;&#x6587; &#39;quoted&#39;</li></ul>",
            "<!-- a comment -->",
            "<p>Tail &lt;tag&gt; &quot;q&quot;</p>",
            "</body></html>"
        );
        let raw = format!("Subject: html\r\nContent-Type: text/html; charset=utf-8\r\n\r\n{html}");
        let mail = parse_message(raw.as_bytes()).unwrap();
        let text = mail.body_text.expect("html body should be converted");
        assert_eq!(
            text,
            "第一段 & 内容\n第二行\n换行\n菜品 中文 'quoted'\nTail <tag> \"q\""
        );
        assert!(!text.contains("alert"));
        assert!(!text.contains("color: red"));
        assert!(!text.contains("<p>"));
        assert!(!text.contains("&amp;"));
        assert!(mail.attachments.is_empty());
    }

    #[test]
    fn html_table_and_entities() {
        let raw = "Subject: t\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<table><tr><td>A</td><td>B</td></tr><tr><td>C</td><td>D</td></tr></table>";
        let mail = parse_message(raw.as_bytes()).unwrap();
        assert_eq!(mail.body_text.as_deref(), Some("A B\nC D"));
    }

    #[test]
    fn html_only_used_when_no_plain() {
        let raw = concat!(
            "Subject: x\r\n",
            "Content-Type: multipart/mixed; boundary=mix\r\n",
            "\r\n",
            "--mix\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "\r\n",
            "plain wins\r\n",
            "--mix\r\n",
            "Content-Type: text/html; charset=utf-8\r\n",
            "\r\n",
            "<p>html loses</p>\r\n",
            "--mix--\r\n"
        );
        let mail = parse_message(raw.as_bytes()).unwrap();
        assert_eq!(mail.body_text.as_deref(), Some("plain wins"));
        assert!(mail.attachments.is_empty());
    }

    // ----- parse_message: attachments and nesting -----

    #[test]
    fn rfc2231_and_rfc2047_filenames() {
        // "记录.csv" UTF-8 base64 = 6K6w5b2VLmNzdg==
        let raw = concat!(
            "Subject: x\r\n",
            "Content-Type: multipart/mixed; boundary=\"mix-1\"\r\n",
            "\r\n",
            "--mix-1\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "\r\n",
            "body\r\n",
            "--mix-1\r\n",
            "Content-Type: text/csv; charset=gbk\r\n",
            "Content-Disposition: attachment; filename*=UTF-8''%E8%AE%B0%E5%BD%95.csv\r\n",
            "Content-Transfer-Encoding: base64\r\n",
            "\r\n",
            "YW1vdW50LHRpdGxlLG5vdGUKMzUs5Y2I6aWtLOWFrOWPuOalvOS4iwo=\r\n",
            "--mix-1\r\n",
            "Content-Type: text/csv\r\n",
            "Content-Disposition: attachment; filename=\"=?UTF-8?B?6K6w5b2VLmNzdg==?=\"\r\n",
            "\r\n",
            "amount,title\r\n35,lunch\r\n",
            "--mix-1\r\n",
            "Content-Type: text/csv\r\n",
            "Content-Disposition: attachment;\r\n",
            " filename*0*=UTF-8''%E8%AE%B0; filename*1*=%E5%BD%95.csv\r\n",
            "\r\n",
            "amount,title\r\n35,lunch\r\n",
            "--mix-1--\r\n"
        );
        let mail = parse_message(raw.as_bytes()).unwrap();
        assert_eq!(mail.body_text.as_deref(), Some("body"));
        assert_eq!(mail.attachments.len(), 3);

        let a0 = &mail.attachments[0];
        assert_eq!(a0.file_name, "记录.csv");
        assert_eq!(a0.mime, "text/csv");
        assert_eq!(a0.charset.as_deref(), Some("gbk"));
        assert_eq!(a0.data, "amount,title,note\n35,午饭,公司楼下\n".as_bytes());

        let a1 = &mail.attachments[1];
        assert_eq!(a1.file_name, "记录.csv");
        assert_eq!(a1.charset, None);
        assert_eq!(a1.data, b"amount,title\r\n35,lunch");

        let a2 = &mail.attachments[2];
        assert_eq!(a2.file_name, "记录.csv");
        assert_eq!(a2.data, b"amount,title\r\n35,lunch");
    }

    #[test]
    fn attachment_classification() {
        // Data MIME types are attachments even with inline/no disposition.
        let raw = concat!(
            "Subject: x\r\n",
            "Content-Type: multipart/mixed; boundary=b\r\n",
            "\r\n",
            "--b\r\n",
            "Content-Type: text/csv\r\n",
            "\r\n",
            "a,b\r\n1,2\r\n",
            "--b\r\n",
            "Content-Type: application/json\r\n",
            "Content-Disposition: inline\r\n",
            "\r\n",
            "[]\r\n",
            "--b\r\n",
            "Content-Type: application/octet-stream; name=\"data.csv\"\r\n",
            "Content-Transfer-Encoding: base64\r\n",
            "\r\n",
            "YSxiCjEsMgo=\r\n",
            "--b\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "Content-Disposition: attachment; filename=\"notes.txt\"\r\n",
            "\r\n",
            "attached text\r\n",
            "--b\r\n",
            "Content-Type: text/html; charset=utf-8\r\n",
            "Content-Disposition: attachment; filename=\"page.html\"\r\n",
            "\r\n",
            "<p>attached html</p>\r\n",
            "--b\r\n",
            "Content-Type: image/png\r\n",
            "Content-Transfer-Encoding: base64\r\n",
            "\r\n",
            "iVBORw0KGgo=\r\n",
            "--b\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "\r\n",
            "real body\r\n",
            "--b--\r\n"
        );
        let mail = parse_message(raw.as_bytes()).unwrap();
        // Only the inline text/plain without filename is the body.
        assert_eq!(mail.body_text.as_deref(), Some("real body"));
        assert_eq!(mail.attachments.len(), 6);
        assert_eq!(mail.attachments[0].mime, "text/csv");
        assert_eq!(mail.attachments[0].data, b"a,b\r\n1,2");
        assert_eq!(mail.attachments[1].mime, "application/json");
        assert_eq!(mail.attachments[1].data, b"[]");
        assert_eq!(mail.attachments[2].file_name, "data.csv");
        assert_eq!(mail.attachments[2].mime, "application/octet-stream");
        assert_eq!(mail.attachments[2].data, b"a,b\n1,2\n");
        assert_eq!(mail.attachments[3].file_name, "notes.txt");
        assert_eq!(mail.attachments[3].mime, "text/plain");
        assert_eq!(mail.attachments[3].data, b"attached text");
        assert_eq!(mail.attachments[4].file_name, "page.html");
        assert_eq!(mail.attachments[4].mime, "text/html");
        assert_eq!(mail.attachments[5].mime, "image/png");
        assert!(mail.attachments[5]
            .data
            .starts_with(&[0x89, b'P', b'N', b'G']));
    }

    #[test]
    fn rfc2231_continuations_language_and_gbk() {
        // Continuation segments, with the charset declared on the first starred segment.
        let params = vec![
            ("filename*0*".to_string(), "UTF-8''%E8%AE%B0".to_string()),
            ("filename*1*".to_string(), "%E5%BD%95.csv".to_string()),
        ];
        assert_eq!(
            extract_filename(&params, "filename").as_deref(),
            Some("记录.csv")
        );
        // Non-starred continuation segments are literal.
        let params = vec![
            ("filename*0".to_string(), "part-".to_string()),
            ("filename*1".to_string(), "two.csv".to_string()),
        ];
        assert_eq!(
            extract_filename(&params, "filename").as_deref(),
            Some("part-two.csv")
        );
        // Language tag is ignored; `+` is not turned into a space.
        let params = vec![(
            "filename*".to_string(),
            "UTF-8'en'%E8%AE%B0%E5%BD%95+a.csv".to_string(),
        )];
        assert_eq!(
            extract_filename(&params, "filename").as_deref(),
            Some("记录+a.csv")
        );
        // Extended value wins over the plain fallback.
        let params = vec![
            ("filename".to_string(), "fallback.csv".to_string()),
            (
                "filename*".to_string(),
                "UTF-8''%E8%AE%B0%E5%BD%95.csv".to_string(),
            ),
        ];
        assert_eq!(
            extract_filename(&params, "filename").as_deref(),
            Some("记录.csv")
        );
        // GBK charset inside RFC 2231 (Windows CP936).
        #[cfg(windows)]
        {
            let params = vec![("filename*".to_string(), "GBK''%BC%C7%C2%BC.csv".to_string())];
            assert_eq!(
                extract_filename(&params, "filename").as_deref(),
                Some("记录.csv")
            );
        }
        // Plain parameter: RFC 2047 decoded; `name` works the same way.
        let params = vec![(
            "name".to_string(),
            "=?UTF-8?B?6K6w5b2VLmNzdg==?=".to_string(),
        )];
        assert_eq!(
            extract_filename(&params, "name").as_deref(),
            Some("记录.csv")
        );
    }

    #[test]
    fn nested_multipart_and_related() {
        // mixed{ related{ html + inline image }, plain text, attachment }, with plain preferred.
        let raw = concat!(
            "Subject: nested\r\n",
            "Content-Type: multipart/mixed; boundary=\"outer\"\r\n",
            "\r\n",
            "--outer\r\n",
            "Content-Type: multipart/related; boundary=\"rel\"\r\n",
            "\r\n",
            "--rel\r\n",
            "Content-Type: text/html; charset=utf-8\r\n",
            "\r\n",
            "<p>html body</p>\r\n",
            "--rel\r\n",
            "Content-Type: image/png\r\n",
            "Content-ID: <img1>\r\n",
            "\r\n",
            "PNGDATA\r\n",
            "--rel--\r\n",
            "--outer\r\n",
            "Content-Type: multipart/alternative; boundary=\"alt\"\r\n",
            "\r\n",
            "--alt\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "\r\n",
            "nested plain\r\n",
            "--alt\r\n",
            "Content-Type: text/html; charset=utf-8\r\n",
            "\r\n",
            "<p>nested html</p>\r\n",
            "--alt--\r\n",
            "--outer\r\n",
            "Content-Type: text/csv; name=\"records.csv\"\r\n",
            "\r\n",
            "amount,title\r\n35,午饭\r\n",
            "--outer--\r\n"
        );
        let mail = parse_message(raw.as_bytes()).unwrap();
        assert_eq!(mail.body_text.as_deref(), Some("nested plain"));
        assert_eq!(mail.attachments.len(), 2);
        assert_eq!(mail.attachments[0].mime, "image/png");
        assert_eq!(mail.attachments[0].data, b"PNGDATA");
        assert_eq!(mail.attachments[1].file_name, "records.csv");
        assert_eq!(mail.attachments[1].mime, "text/csv");
    }

    #[test]
    fn boundary_prefix_like_lines_are_content_not_delimiters() {
        let body = concat!(
            "--b\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "\r\n",
            "--boundary-not-really\r\n",
            "--b-extra\r\n",
            "still body\r\n",
            "--b--\r\n"
        );
        let raw = format!("Subject: x\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n{body}");
        let mail = parse_message(raw.as_bytes()).unwrap();
        assert_eq!(
            mail.body_text.as_deref(),
            Some("--boundary-not-really\r\n--b-extra\r\nstill body")
        );
    }

    #[test]
    fn missing_closing_boundary_still_parses_last_part() {
        let raw = concat!(
            "Subject: x\r\n",
            "Content-Type: multipart/mixed; boundary=b\r\n",
            "\r\n",
            "--b\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "\r\n",
            "hello\r\n",
            "--b\r\n",
            "Content-Type: text/csv\r\n",
            "\r\n",
            "amount,title\r\n35,x\r\n"
        );
        let mail = parse_message(raw.as_bytes()).unwrap();
        assert_eq!(mail.body_text.as_deref(), Some("hello"));
        assert_eq!(mail.attachments.len(), 1);
        assert_eq!(mail.attachments[0].data, b"amount,title\r\n35,x");
    }

    // ----- malformed / robustness -----

    #[test]
    fn malformed_mime_never_panics_and_salvages_text() {
        // Empty message.
        let mail = parse_message(b"").unwrap();
        assert!(mail.body_text.is_none());
        assert!(mail.attachments.is_empty());

        // multipart with no boundary param: body treated as one text part.
        let raw = "Subject: x\r\nContent-Type: multipart/mixed\r\n\r\n35 午饭\r\n";
        let mail = parse_message(raw.as_bytes()).unwrap();
        assert_eq!(mail.body_text.as_deref(), Some("35 午饭\r\n"));

        // multipart with boundary but no delimiters found: fallback to text.
        let raw =
            "Subject: x\r\nContent-Type: multipart/mixed; boundary=missing\r\n\r\njust text\r\n";
        let mail = parse_message(raw.as_bytes()).unwrap();
        assert_eq!(mail.body_text.as_deref(), Some("just text\r\n"));

        // Malformed HTML multipart fallback sniffs HTML.
        let raw = "Subject: x\r\nContent-Type: multipart/mixed\r\n\r\n<html><body><p>hi</p></body></html>";
        let mail = parse_message(raw.as_bytes()).unwrap();
        assert_eq!(mail.body_text.as_deref(), Some("hi"));

        // Unknown charset and transfer encoding pass through without failing.
        let raw = concat!(
            "Subject: x\r\n",
            "Content-Type: text/plain; charset=x-unknown; foo=bar\r\n",
            "Content-Transfer-Encoding: x-weird\r\n",
            "\r\n",
            "plain text\r\n"
        );
        let mail = parse_message(raw.as_bytes()).unwrap();
        assert_eq!(mail.body_text.as_deref(), Some("plain text\r\n"));

        // Garbage binary input.
        let garbage: Vec<u8> = (0u8..=255).collect();
        let _ = parse_message(&garbage).unwrap();
        let _ = parse_headers(&garbage).unwrap();

        // Headers with no colon and no blank line: whole thing is treated as body text.
        let mail = parse_message(b"just a body without headers").unwrap();
        assert_eq!(
            mail.body_text.as_deref(),
            Some("just a body without headers")
        );
    }

    #[test]
    fn part_without_headers_is_treated_as_body() {
        let raw = concat!(
            "Subject: x\r\n",
            "Content-Type: multipart/mixed; boundary=b\r\n",
            "\r\n",
            "--b\r\n",
            "headerless part body\r\n",
            "--b--\r\n"
        );
        let mail = parse_message(raw.as_bytes()).unwrap();
        assert_eq!(mail.body_text.as_deref(), Some("headerless part body"));
    }

    #[test]
    fn malformed_structured_headers_are_tolerated() {
        // Missing `;` between mime and charset.
        let raw = "Subject: x\r\nContent-Type: text/plain charset=\"utf-8\"\r\n\r\nhello\r\n";
        let mail = parse_message(raw.as_bytes()).unwrap();
        assert_eq!(mail.body_text.as_deref(), Some("hello\r\n"));

        // Quoted boundary containing punctuation.
        let raw = concat!(
            "Subject: x\r\n",
            "Content-Type: multipart/mixed; boundary=\"=_Part_123:abc\"\r\n",
            "\r\n",
            "--=_Part_123:abc\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "\r\n",
            "quoted boundary\r\n",
            "--=_Part_123:abc--\r\n"
        );
        let mail = parse_message(raw.as_bytes()).unwrap();
        assert_eq!(mail.body_text.as_deref(), Some("quoted boundary"));

        // Content-Transfer-Encoding value with uppercase / surrounding spaces.
        let raw = "Subject: x\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding:  BASE64 \r\n\r\n5rWL6K+V";
        let mail = parse_message(raw.as_bytes()).unwrap();
        assert_eq!(mail.body_text.as_deref(), Some("测试"));
    }

    #[test]
    fn plain_text_with_filename_is_attachment_not_body() {
        let raw = concat!(
            "Subject: x\r\n",
            "Content-Type: multipart/mixed; boundary=b\r\n",
            "\r\n",
            "--b\r\n",
            "Content-Type: text/plain; charset=utf-8; name=\"note.txt\"\r\n",
            "\r\n",
            "file text\r\n",
            "--b--\r\n"
        );
        let mail = parse_message(raw.as_bytes()).unwrap();
        assert!(mail.body_text.is_none());
        assert_eq!(mail.attachments.len(), 1);
        assert_eq!(mail.attachments[0].file_name, "note.txt");
        assert_eq!(mail.attachments[0].data, b"file text");
    }
}

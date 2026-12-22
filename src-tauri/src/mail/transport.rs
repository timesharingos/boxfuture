//! Native TLS SMTP/IMAP transport.
//!
//! Implemented directly on `rustls` + `webpki-roots` (no curl, no external process):
//! - SMTP: implicit TLS (`ssl`), STARTTLS (`starttls`), or plain TCP (`none`, tests/local only).
//! - IMAP: implicit TLS, STARTTLS, or plain TCP. RFC 2971 `ID` is sent before `SELECT`
//!   whenever the server advertises `ID` (163/126 require it).
//!
//! Security notes:
//! - Certificates and hostnames are always verified; there is deliberately no
//!   "skip verification" switch.
//! - Passwords/authorization codes never appear in error messages. Server responses
//!   are truncated before being included in errors.
//! - Commands are built from validated fields, so CR/LF cannot be injected.
//! - This module only does transport: account/permission checks and parsing live
//!   in the callers.

use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

/// EHLO argument; a fixed, syntactically valid domain is enough for all providers.
const EHLO_DOMAIN: &str = "boxfuture.local";

/// Maximum accepted raw message passed to `send_mail` (guards against accidental OOM).
const MAX_SEND_MESSAGE: usize = 64 * 1024 * 1024;
/// Maximum length of a single SMTP response line.
const SMTP_MAX_LINE: usize = 16 * 1024;
/// Maximum number of lines in one (multi-line) SMTP reply.
const SMTP_MAX_LINES: usize = 200;

/// Maximum length of a single IMAP response line (a `* SEARCH` line can be long).
const IMAP_MAX_LINE: usize = 256 * 1024;
/// Maximum aggregate text bytes read while waiting for one tagged completion.
const IMAP_MAX_TEXT: usize = 4 * 1024 * 1024;
/// Maximum untagged responses accepted for one command.
const IMAP_MAX_RESPONSES: usize = 4096;
/// Header fetch literal limit (2 MiB).
const HEADER_LITERAL_LIMIT: usize = 2 * 1024 * 1024;
/// Full message fetch literal limit (16 MiB).
const MESSAGE_LITERAL_LIMIT: usize = 16 * 1024 * 1024;
/// Literal limit for commands that should never carry one.
const SMALL_LITERAL_LIMIT: usize = 128 * 1024;

/// Server responses embedded in error strings are truncated to this many characters.
const ERROR_SNIPPET_CHARS: usize = 400;

#[cfg(not(test))]
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
#[cfg(test)]
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

#[cfg(not(test))]
const IO_TIMEOUT: Duration = Duration::from_secs(30);
#[cfg(test)]
const IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Best-effort QUIT/LOGOUT wait; keeps cleanup from blocking for the full I/O timeout.
const GOODBYE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone)]
pub struct TransportConfig {
    pub address: String,
    pub login: String,
    pub password: String,
    pub smtp_host: String,
    pub smtp_port: u16,
    /// "ssl" (implicit TLS) | "starttls" | "none"
    pub smtp_security: String,
    pub imap_host: String,
    pub imap_port: u16,
    /// "ssl" (implicit TLS) | "starttls" | "none"
    pub imap_security: String,
}

// ---------------------------------------------------------------------------
// Shared helpers: validation, truncation, TLS, buffered connection
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Security {
    /// Implicit TLS (SMTPS 465 / IMAPS 993).
    Ssl,
    /// Plain connect, then STARTTLS/STLS upgrade (587 / 143).
    StartTls,
    /// Plain TCP; tests and local relays only.
    None,
}

fn parse_security(value: &str, proto: &str) -> Result<Security, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "ssl" => Ok(Security::Ssl),
        "starttls" => Ok(Security::StartTls),
        "none" => Ok(Security::None),
        other => Err(format!(
            "{proto} 安全模式无效：{other:?}（仅支持 ssl、starttls、none）"
        )),
    }
}

fn validate_host(host: &str, proto: &str) -> Result<(), String> {
    if host.is_empty() {
        return Err(format!("{proto} 服务器地址为空"));
    }
    if host.len() > 253 {
        return Err(format!("{proto} 服务器地址过长（{} 字节）", host.len()));
    }
    if host.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(format!(
            "{proto} 服务器地址包含空白或控制字符，已拒绝：{host:?}"
        ));
    }
    if host.contains("://")
        || host.contains('/')
        || host.contains('\\')
        || host.contains('@')
        || host.contains('?')
        || host.contains('#')
    {
        return Err(format!(
            "{proto} 服务器地址不应包含协议前缀、路径或 @：{host:?}（请只填写主机名，例如 smtp.163.com）"
        ));
    }
    if host.contains(':') && host.parse::<IpAddr>().is_err() {
        return Err(format!(
            "{proto} 服务器地址不应包含端口（端口由单独字段配置）：{host:?}"
        ));
    }
    if !host.is_ascii() {
        return Err(format!(
            "{proto} 服务器地址仅支持 ASCII 域名或 IP 地址：{host:?}"
        ));
    }
    Ok(())
}

/// Reject empty/control-character credentials. Nothing here is ever echoed back.
fn validate_credentials(login: &str, password: &str) -> Result<(), String> {
    if login.is_empty() {
        return Err("登录名（邮箱地址）为空，无法认证".into());
    }
    if password.is_empty() {
        return Err("密码/授权码为空，无法认证".into());
    }
    if login.chars().any(|c| c.is_control()) {
        return Err("登录名包含非法控制字符（换行、制表符等），已拒绝".into());
    }
    if password.chars().any(|c| c.is_control()) {
        return Err("密码/授权码包含非法控制字符（换行、制表符等），已拒绝".into());
    }
    Ok(())
}

/// Strict, simple mailbox validation: ASCII, one `@`, a dotted domain and no
/// characters that could break SMTP commands (CR/LF/whitespace/angle brackets/commas).
fn validate_mailbox(addr: &str, what: &str) -> Result<(), String> {
    if addr.is_empty() {
        return Err(format!("{what}邮箱地址为空"));
    }
    if addr.len() > 320 {
        return Err(format!("{what}邮箱地址过长（{} 字节）", addr.len()));
    }
    if !addr.is_ascii() {
        return Err(format!(
            "{what}邮箱地址包含非 ASCII 字符，暂不支持：{addr:?}"
        ));
    }
    if addr.bytes().any(|b| {
        b <= 0x20
            || b == 0x7f
            || matches!(
                b,
                b'<' | b'>' | b',' | b';' | b'"' | b'\\' | b'(' | b')' | b':' | b'[' | b']'
            )
    }) {
        return Err(format!(
            "{what}邮箱地址包含非法字符（空白、控制字符或 <>(),;:\"\\[] 等），已拒绝：{addr:?}"
        ));
    }
    let mut parts = addr.split('@');
    let local = parts.next().unwrap_or("");
    let domain = parts.next().unwrap_or("");
    if parts.next().is_some() || local.is_empty() || domain.is_empty() {
        return Err(format!(
            "{what}邮箱地址格式无效（应形如 user@example.com）：{addr:?}"
        ));
    }
    // The local part may contain any printable ASCII that survived the checks above
    // (whitespace, controls, `<>(),;:\"\\[]` and extra `@` were already rejected). Only
    // pathological dot placement is rejected, so addresses such as
    // `o'brien@example.org` or `a/b@example.org` still work. Domain labels stay
    // conservative (letters/digits/hyphen).
    if local.starts_with('.') || local.ends_with('.') || local.contains("..") {
        return Err(format!("{what}邮箱地址的用户名部分格式无效：{addr:?}"));
    }
    if !domain.contains('.') {
        return Err(format!(
            "{what}邮箱地址的域名缺少点号（例如 example.com）：{addr:?}"
        ));
    }
    for label in domain.split('.') {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(format!("{what}邮箱地址的域名格式无效：{addr:?}"));
        }
    }
    Ok(())
}

/// Collapse a server response into one readable, truncated line for error messages.
fn snippet(text: &str, max_chars: usize) -> String {
    let cleaned: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() > max_chars {
        let mut out: String = collapsed.chars().take(max_chars).collect();
        out.push('…');
        out
    } else {
        collapsed
    }
}

/// Redact known credential strings from a server response before putting it into an
/// error message. This is defense in depth for the "server echoes the credential back"
/// failure mode: our own error strings never include credentials, but a remote server
/// could echo them. Short secrets are skipped so ordinary text is not mangled.
fn redact_secrets(text: &str, secrets: &[String]) -> String {
    let mut out = text.to_string();
    for secret in secrets {
        if secret.len() >= 4 {
            out = out.replace(secret.as_str(), "***");
        }
    }
    out
}

/// Forms in which a credential could show up in an SMTP error: raw password, base64
/// password, base64 login (AUTH LOGIN) and the whole AUTH PLAIN payload token.
fn smtp_secret_variants(cfg: &TransportConfig) -> Vec<String> {
    let mut payload = Vec::with_capacity(cfg.login.len() + cfg.password.len() + 2);
    payload.push(0);
    payload.extend_from_slice(cfg.login.as_bytes());
    payload.push(0);
    payload.extend_from_slice(cfg.password.as_bytes());
    vec![
        cfg.password.clone(),
        BASE64.encode(cfg.password.as_bytes()),
        BASE64.encode(cfg.login.as_bytes()),
        BASE64.encode(&payload),
    ]
}

/// Forms in which a credential could show up in an IMAP error: raw password, its
/// quoted-string escaped form, and base64 (in case a server reflects something else).
fn imap_secret_variants(password: &str) -> Vec<String> {
    let mut escaped = String::with_capacity(password.len());
    for ch in password.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            c => escaped.push(c),
        }
    }
    vec![
        password.to_string(),
        escaped,
        BASE64.encode(password.as_bytes()),
    ]
}

fn build_tls_config() -> Result<Arc<ClientConfig>, String> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut roots = RootCertStore::empty();
    roots
        .roots
        .extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if roots.roots.is_empty() {
        return Err("TLS 错误：内置根证书库为空，无法建立安全连接".into());
    }
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS 错误：初始化 TLS 协议版本失败：{e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// Wrap an established TCP stream in TLS and complete the handshake eagerly so that
/// certificate/hostname problems surface as `TLS 错误` instead of raw I/O errors.
fn tls_wrap(
    sock: TcpStream,
    host: &str,
    proto: &str,
) -> Result<StreamOwned<ClientConnection, TcpStream>, String> {
    let config = build_tls_config()?;
    let server_name = ServerName::try_from(host.to_string()).map_err(|_| {
        format!("TLS 错误：{proto} 服务器主机名无法用于 TLS 校验：{host:?}（请使用有效的域名或 IP 地址）")
    })?;
    let conn = ClientConnection::new(config, server_name)
        .map_err(|e| format!("TLS 错误：初始化到 {host} 的 TLS 连接失败：{e}"))?;
    let mut stream = StreamOwned::new(conn, sock);
    loop {
        match stream.conn.complete_io(&mut stream.sock) {
            Ok((read, written)) => {
                if !stream.conn.is_handshaking() {
                    break;
                }
                if read == 0 && written == 0 {
                    return Err(format!(
                        "TLS 错误：{proto} 与 {host} 的 TLS 握手未取得进展（连接可能已被服务器关闭）"
                    ));
                }
            }
            Err(e) => {
                return Err(format!(
                    "TLS 错误：{proto} 与 {host} 的 TLS 握手失败：{e}（已开启证书链与主机名校验，不支持跳过校验；请检查服务器地址/端口、系统时间与网络环境）"
                ));
            }
        }
    }
    Ok(stream)
}

fn io_error_msg(ctx: &str, host: &str, is_tls: bool, err: &std::io::Error) -> String {
    match err.kind() {
        ErrorKind::TimedOut | ErrorKind::WouldBlock => {
            format!("超时：{ctx}（{host}）：等待服务器响应或写入超时（{err}）")
        }
        ErrorKind::UnexpectedEof => {
            format!("网络错误：{ctx}（{host}）：连接被服务器异常关闭（{err}）")
        }
        ErrorKind::InvalidData if is_tls => format!("TLS 错误：{ctx}（{host}）：{err}"),
        _ => format!("网络错误：{ctx}（{host}）：{err}"),
    }
}

enum StreamKind {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
    Closed,
}

/// A TCP/TLS connection with our own read buffer.
///
/// Keeping the buffer here (instead of a `BufReader`) lets us read literals in bulk
/// while still being able to assert that *no* plaintext is buffered before a
/// STARTTLS upgrade.
struct Conn {
    kind: StreamKind,
    host: String,
    read_buf: Vec<u8>,
    read_pos: usize,
}

impl Conn {
    fn connect(host: &str, port: u16, security: Security, proto: &str) -> Result<Self, String> {
        validate_host(host, proto)?;
        if port == 0 {
            return Err(format!(
                "{proto} 端口无效：0（请填写正确端口，如 SSL 465/993、STARTTLS 587/143）"
            ));
        }
        let addrs: Vec<SocketAddr> = (host, port)
            .to_socket_addrs()
            .map_err(|e| format!("网络错误：{proto} 无法解析主机 {host}：{e}"))?
            .collect();
        if addrs.is_empty() {
            return Err(format!(
                "网络错误：{proto} 无法解析主机 {host}（没有可用地址）"
            ));
        }
        let mut sock: Option<TcpStream> = None;
        let mut last_err: Option<std::io::Error> = None;
        for addr in &addrs {
            match TcpStream::connect_timeout(addr, CONNECT_TIMEOUT) {
                Ok(s) => {
                    sock = Some(s);
                    break;
                }
                Err(e) => last_err = Some(e),
            }
        }
        let sock = match (sock, last_err) {
            (Some(s), _) => s,
            (None, Some(e)) => {
                return Err(match e.kind() {
                    ErrorKind::TimedOut => {
                        format!("超时：{proto} 连接 {host}:{port} 超时（{e}）")
                    }
                    _ => format!(
                        "网络错误：{proto} 无法连接 {host}:{port}（请检查网络、服务器地址与端口）：{e}"
                    ),
                });
            }
            (None, None) => {
                return Err(format!(
                    "网络错误：{proto} 无法连接 {host}:{port}（无可用地址）"
                ));
            }
        };
        sock.set_read_timeout(Some(IO_TIMEOUT))
            .map_err(|e| format!("网络错误：{proto} 设置读取超时失败：{e}"))?;
        sock.set_write_timeout(Some(IO_TIMEOUT))
            .map_err(|e| format!("网络错误：{proto} 设置写入超时失败：{e}"))?;
        let _ = sock.set_nodelay(true);
        let mut conn = Conn {
            kind: StreamKind::Plain(sock),
            host: host.to_string(),
            read_buf: Vec::new(),
            read_pos: 0,
        };
        if security == Security::Ssl {
            conn.upgrade_tls(host, proto)?;
        }
        Ok(conn)
    }

    /// Upgrade a plain connection to TLS (STARTTLS/STLS). Fails if any plaintext bytes
    /// are still buffered, because those would be lost or misinterpreted after the upgrade.
    fn upgrade_tls(&mut self, host: &str, proto: &str) -> Result<(), String> {
        let unread = self.read_buf.len().saturating_sub(self.read_pos);
        if unread > 0 {
            return Err(format!(
                "协议错误：{proto} 在 STARTTLS 升级前仍有 {unread} 字节未读数据，无法安全升级 TLS"
            ));
        }
        let kind = std::mem::replace(&mut self.kind, StreamKind::Closed);
        match kind {
            StreamKind::Plain(sock) => {
                self.read_buf.clear();
                self.read_pos = 0;
                let tls = tls_wrap(sock, host, proto)?;
                self.kind = StreamKind::Tls(Box::new(tls));
                Ok(())
            }
            other => {
                self.kind = other;
                Err(format!(
                    "协议错误：{proto} 当前连接不是明文状态，无法执行 STARTTLS 升级"
                ))
            }
        }
    }

    fn set_read_timeout(&mut self, dur: Option<Duration>) -> Result<(), String> {
        let res = match &mut self.kind {
            StreamKind::Plain(s) => s.set_read_timeout(dur),
            StreamKind::Tls(s) => s.sock.set_read_timeout(dur),
            StreamKind::Closed => {
                return Err(format!(
                    "网络错误：设置读取超时失败（{} 连接已关闭）",
                    self.host
                ))
            }
        };
        res.map_err(|e| format!("网络错误：设置读取超时失败（{}）：{e}", self.host))
    }

    fn write_all(&mut self, data: &[u8], ctx: &str) -> Result<(), String> {
        let is_tls = matches!(self.kind, StreamKind::Tls(_));
        let res = match &mut self.kind {
            StreamKind::Plain(s) => s.write_all(data),
            StreamKind::Tls(s) => s.write_all(data),
            StreamKind::Closed => {
                return Err(format!(
                    "网络错误：{ctx}（{}）：连接已关闭，无法发送数据",
                    self.host
                ))
            }
        };
        res.map_err(|e| io_error_msg(ctx, &self.host, is_tls, &e))
    }

    fn flush(&mut self, ctx: &str) -> Result<(), String> {
        let is_tls = matches!(self.kind, StreamKind::Tls(_));
        let res = match &mut self.kind {
            StreamKind::Plain(s) => s.flush(),
            StreamKind::Tls(s) => s.flush(),
            StreamKind::Closed => {
                return Err(format!(
                    "网络错误：{ctx}（{}）：连接已关闭，无法发送数据",
                    self.host
                ))
            }
        };
        res.map_err(|e| io_error_msg(ctx, &self.host, is_tls, &e))
    }

    /// Read more bytes into `read_buf` (which must be empty / fully consumed).
    /// Returns `Ok(0)` on EOF.
    fn fill(&mut self, ctx: &str) -> Result<usize, String> {
        let is_tls = matches!(self.kind, StreamKind::Tls(_));
        let mut tmp = [0u8; 8192];
        loop {
            let res = match &mut self.kind {
                StreamKind::Plain(s) => s.read(&mut tmp),
                StreamKind::Tls(s) => s.read(&mut tmp),
                StreamKind::Closed => {
                    return Err(format!("网络错误：{ctx}（{}）：连接已关闭", self.host))
                }
            };
            match res {
                Ok(n) => {
                    if n > 0 {
                        self.read_buf.clear();
                        self.read_pos = 0;
                        self.read_buf.extend_from_slice(&tmp[..n]);
                    }
                    return Ok(n);
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(io_error_msg(ctx, &self.host, is_tls, &e)),
            }
        }
    }

    /// Read one line (through `\n`), strip the trailing CRLF/LF. Fails on EOF without a
    /// complete line and on lines longer than `max_len`.
    fn read_line(&mut self, max_len: usize, ctx: &str) -> Result<Vec<u8>, String> {
        let mut out: Vec<u8> = Vec::new();
        loop {
            if self.read_pos >= self.read_buf.len() {
                self.read_buf.clear();
                self.read_pos = 0;
                let got = self.fill(ctx)?;
                if got == 0 {
                    if out.is_empty() {
                        return Err(format!(
                            "网络错误：{ctx}（{}）：连接被服务器关闭（未收到完整响应）",
                            self.host
                        ));
                    }
                    return Err(format!(
                        "网络错误：{ctx}（{}）：连接被服务器关闭（响应缺少 CRLF 结尾）",
                        self.host
                    ));
                }
            }
            let start = self.read_pos;
            let end = self.read_buf.len();
            if let Some(rel) = self.read_buf[start..end].iter().position(|&b| b == b'\n') {
                let take_end = start + rel + 1;
                out.extend_from_slice(&self.read_buf[start..take_end]);
                self.read_pos = take_end;
                if out.len() > max_len {
                    return Err(format!(
                        "协议错误：{ctx}：服务器响应行过长（超过 {max_len} 字节）"
                    ));
                }
                if out.last() == Some(&b'\n') {
                    out.pop();
                }
                if out.last() == Some(&b'\r') {
                    out.pop();
                }
                return Ok(out);
            }
            out.extend_from_slice(&self.read_buf[start..end]);
            self.read_pos = end;
            if out.len() > max_len {
                return Err(format!(
                    "协议错误：{ctx}：服务器响应行过长（超过 {max_len} 字节）"
                ));
            }
        }
    }

    /// Read exactly `n` bytes (used for IMAP literals). Any byte value is preserved.
    fn read_exact(&mut self, n: usize, ctx: &str) -> Result<Vec<u8>, String> {
        let mut out: Vec<u8> = Vec::with_capacity(n.min(1024 * 1024));
        while out.len() < n {
            if self.read_pos >= self.read_buf.len() {
                self.read_buf.clear();
                self.read_pos = 0;
                let got = self.fill(ctx)?;
                if got == 0 {
                    return Err(format!(
                        "网络错误：{ctx}（{}）：读取 literal 时连接被服务器关闭（已读取 {} / {} 字节）",
                        self.host,
                        out.len(),
                        n
                    ));
                }
            }
            let avail_end = self.read_buf.len();
            let take = (avail_end - self.read_pos).min(n - out.len());
            out.extend_from_slice(&self.read_buf[self.read_pos..self.read_pos + take]);
            self.read_pos += take;
        }
        Ok(out)
    }

    fn close(&mut self) {
        match std::mem::replace(&mut self.kind, StreamKind::Closed) {
            StreamKind::Plain(s) => {
                let _ = s.shutdown(Shutdown::Both);
            }
            StreamKind::Tls(s) => {
                let _ = s.sock.shutdown(Shutdown::Both);
            }
            StreamKind::Closed => {}
        }
        self.read_buf.clear();
        self.read_pos = 0;
    }
}

// ---------------------------------------------------------------------------
// SMTP
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct SmtpReply {
    code: u16,
    /// Text after the `NNN-` / `NNN ` prefix, one entry per line.
    lines: Vec<String>,
}

impl SmtpReply {
    fn summary(&self) -> String {
        format!(
            "{} {}",
            self.code,
            snippet(&self.lines.join(" | "), ERROR_SNIPPET_CHARS)
        )
    }
}

#[derive(Debug, Default, Clone)]
struct SmtpCaps {
    auth: Vec<String>,
    starttls: bool,
}

fn parse_smtp_caps(reply: &SmtpReply) -> SmtpCaps {
    let mut caps = SmtpCaps::default();
    for raw in &reply.lines {
        let line = raw.trim();
        let upper = line.to_ascii_uppercase();
        if upper == "STARTTLS" || upper.starts_with("STARTTLS ") {
            caps.starttls = true;
        }
        // Accept both "AUTH PLAIN LOGIN" and the legacy "AUTH=PLAIN LOGIN" spelling.
        if upper.starts_with("AUTH ") || upper.starts_with("AUTH=") {
            for tok in line[5..].split_whitespace() {
                let mech = tok
                    .trim_matches(|c| c == '=' || c == ',' || c == ';')
                    .to_ascii_uppercase();
                if !mech.is_empty() {
                    caps.auth.push(mech);
                }
            }
        }
    }
    caps.auth.sort();
    caps.auth.dedup();
    caps
}

fn smtp_write_line(conn: &mut Conn, line: &str, stage: &str) -> Result<(), String> {
    let mut wire = Vec::with_capacity(line.len() + 2);
    wire.extend_from_slice(line.as_bytes());
    wire.extend_from_slice(b"\r\n");
    conn.write_all(&wire, stage)?;
    conn.flush(stage)
}

/// Read one (possibly multi-line) SMTP reply. Enforces `SMTP_MAX_LINE`/`SMTP_MAX_LINES`
/// and rejects malformed or inconsistent continuation codes.
fn read_smtp_reply(conn: &mut Conn, stage: &str) -> Result<SmtpReply, String> {
    let mut lines: Vec<String> = Vec::new();
    let mut code: Option<u16> = None;
    loop {
        if lines.len() >= SMTP_MAX_LINES {
            return Err(format!(
                "协议错误：{stage}：SMTP 多行响应超过 {SMTP_MAX_LINES} 行，已中止"
            ));
        }
        let raw = conn.read_line(SMTP_MAX_LINE, stage)?;
        let text = String::from_utf8_lossy(&raw).into_owned();
        let bytes = text.as_bytes();
        if bytes.len() < 3 || !bytes[..3].iter().all(|b| b.is_ascii_digit()) {
            return Err(format!(
                "协议错误：{stage}：SMTP 响应格式无效（应以三位数字状态码开头）：{}",
                snippet(&text, 200)
            ));
        }
        let this_code: u16 = text[..3].parse().map_err(|_| {
            format!(
                "协议错误：{stage}：SMTP 状态码无效：{}",
                snippet(&text, 200)
            )
        })?;
        if let Some(prev) = code {
            if prev != this_code {
                return Err(format!(
                    "协议错误：{stage}：SMTP 多行响应状态码不一致（{prev} / {this_code}）：{}",
                    snippet(&text, 200)
                ));
            }
        } else {
            code = Some(this_code);
        }
        let rest = &text[3..];
        let (continued, message) = if let Some(m) = rest.strip_prefix('-') {
            (true, m)
        } else if let Some(m) = rest.strip_prefix(' ') {
            (false, m)
        } else if rest.is_empty() {
            (false, "")
        } else {
            return Err(format!(
                "协议错误：{stage}：SMTP 响应状态码后缺少分隔符：{}",
                snippet(&text, 200)
            ));
        };
        lines.push(message.trim_end().to_string());
        if !continued {
            break;
        }
    }
    Ok(SmtpReply {
        code: code.unwrap_or(0),
        lines,
    })
}

fn smtp_expect(reply: &SmtpReply, expected: &[u16], stage: &str) -> Result<(), String> {
    if expected.contains(&reply.code) {
        Ok(())
    } else {
        let category = if matches!(reply.code, 530 | 534 | 535 | 538) {
            "认证失败"
        } else {
            "协议错误"
        };
        Err(format!(
            "{category}：{stage} 失败：SMTP 服务器返回 {}",
            reply.summary()
        ))
    }
}

fn smtp_auth_error(stage: &str, reply: &SmtpReply) -> String {
    format!(
        "认证失败：{stage}：SMTP 服务器拒绝认证，返回 {}（请检查邮箱地址与密码/客户端授权码；163/126/QQ/Gmail 通常需要开启 SMTP 并使用授权码，而非网页登录密码）",
        reply.summary()
    )
}

fn smtp_ehlo(conn: &mut Conn) -> Result<SmtpCaps, String> {
    smtp_write_line(conn, &format!("EHLO {EHLO_DOMAIN}"), "SMTP EHLO")?;
    let reply = read_smtp_reply(conn, "SMTP EHLO")?;
    if reply.code != 250 {
        return Err(format!(
            "协议错误：SMTP EHLO 被服务器拒绝：返回 {}（请检查服务器地址、端口与安全模式）",
            reply.summary()
        ));
    }
    Ok(parse_smtp_caps(&reply))
}

fn smtp_auth_plain(conn: &mut Conn, login: &str, password: &str) -> Result<(), String> {
    let stage = "SMTP AUTH PLAIN";
    let mut payload = Vec::with_capacity(login.len() + password.len() + 2);
    payload.push(0);
    payload.extend_from_slice(login.as_bytes());
    payload.push(0);
    payload.extend_from_slice(password.as_bytes());
    let token = BASE64.encode(&payload);
    smtp_write_line(conn, &format!("AUTH PLAIN {token}"), stage)?;
    let mut reply = read_smtp_reply(conn, stage)?;
    if reply.code == 334 {
        // Server ignored the initial response and wants the token as a continuation.
        smtp_write_line(conn, &token, stage)?;
        reply = read_smtp_reply(conn, stage)?;
    }
    if reply.code == 235 {
        Ok(())
    } else {
        Err(smtp_auth_error(stage, &reply))
    }
}

fn smtp_auth_login(conn: &mut Conn, login: &str, password: &str) -> Result<(), String> {
    let stage = "SMTP AUTH LOGIN";
    smtp_write_line(conn, "AUTH LOGIN", stage)?;
    let reply = read_smtp_reply(conn, stage)?;
    if reply.code == 235 {
        return Ok(());
    }
    if reply.code != 334 {
        return Err(smtp_auth_error(stage, &reply));
    }
    smtp_write_line(conn, &BASE64.encode(login.as_bytes()), stage)?;
    let reply = read_smtp_reply(conn, stage)?;
    if reply.code == 235 {
        return Ok(());
    }
    if reply.code != 334 {
        return Err(smtp_auth_error(stage, &reply));
    }
    smtp_write_line(conn, &BASE64.encode(password.as_bytes()), stage)?;
    let reply = read_smtp_reply(conn, stage)?;
    if reply.code == 235 {
        Ok(())
    } else {
        Err(smtp_auth_error(stage, &reply))
    }
}

fn smtp_authenticate(
    conn: &mut Conn,
    cfg: &TransportConfig,
    caps: &SmtpCaps,
) -> Result<(), String> {
    if caps.auth.iter().any(|m| m == "PLAIN") {
        smtp_auth_plain(conn, &cfg.login, &cfg.password)
    } else {
        // No PLAIN advertised: try AUTH LOGIN as required (also the useful error path
        // when the server advertises no AUTH at all).
        smtp_auth_login(conn, &cfg.login, &cfg.password)
    }
}

/// Best-effort QUIT: bounded wait, all errors ignored, connection always closed.
fn smtp_quit(conn: &mut Conn) {
    let _ = conn.set_read_timeout(Some(GOODBYE_TIMEOUT));
    if conn.write_all(b"QUIT\r\n", "SMTP QUIT").is_ok() {
        let _ = conn.flush("SMTP QUIT");
        let _ = read_smtp_reply(conn, "SMTP QUIT");
    }
    conn.close();
}

/// Normalize every line ending to CRLF, dot-stuff lines beginning with `.`, and end
/// with the `\r\n.\r\n` DATA terminator. Binary bytes are otherwise preserved.
fn build_smtp_data(raw: &[u8]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::with_capacity(raw.len() + raw.len() / 32 + 8);
    let mut at_line_start = true;
    let mut i = 0usize;
    while i < raw.len() {
        match raw[i] {
            b'\r' => {
                // Treat CRLF, lone CR and lone LF all as a line ending.
                if i + 1 < raw.len() && raw[i + 1] == b'\n' {
                    i += 2;
                } else {
                    i += 1;
                }
                out.extend_from_slice(b"\r\n");
                at_line_start = true;
            }
            b'\n' => {
                i += 1;
                out.extend_from_slice(b"\r\n");
                at_line_start = true;
            }
            b'.' if at_line_start => {
                out.extend_from_slice(b"..");
                i += 1;
                at_line_start = false;
            }
            b => {
                out.push(b);
                i += 1;
                at_line_start = false;
            }
        }
    }
    if !out.ends_with(b"\r\n") {
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b".\r\n");
    out
}

fn smtp_send_over_conn(
    conn: &mut Conn,
    cfg: &TransportConfig,
    security: Security,
    to: &str,
    wire: &[u8],
) -> Result<(), String> {
    // 1. Greeting.
    let greeting = read_smtp_reply(conn, "SMTP 连接")?;
    if greeting.code != 220 {
        return Err(format!(
            "协议错误：SMTP 服务器未返回 220 问候（实际返回 {}）；请检查端口与安全模式（SSL 465 / STARTTLS 587）",
            greeting.summary()
        ));
    }

    // 2. EHLO (and STARTTLS upgrade + second EHLO when requested).
    let mut caps = smtp_ehlo(conn)?;
    if security == Security::StartTls {
        // Servers that do not advertise STARTTLS often hang or close on the command, so
        // fail fast with a clear hint instead of waiting for the I/O timeout.
        if !caps.starttls {
            return Err(
                "协议错误：SMTP 服务器未在 EHLO 中声明 STARTTLS，无法使用 starttls 模式（请检查端口与安全模式；163/QQ/Gmail 建议使用 ssl/465，STARTTLS 常见为 587）"
                    .into(),
            );
        }
        smtp_write_line(conn, "STARTTLS", "SMTP STARTTLS")?;
        let reply = read_smtp_reply(conn, "SMTP STARTTLS")?;
        smtp_expect(&reply, &[220], "SMTP STARTTLS").map_err(|e| {
            format!(
                "{e}（STARTTLS 升级失败：请确认服务器支持 STARTTLS 且端口正确，或改用 ssl 模式）"
            )
        })?;
        conn.upgrade_tls(&cfg.smtp_host, "SMTP")?;
        caps = smtp_ehlo(conn)?;
    }

    // 3. Authentication (AUTH PLAIN preferred when advertised, otherwise AUTH LOGIN).
    smtp_authenticate(conn, cfg, &caps)?;

    // 4. Envelope and DATA. Addresses were validated, so they cannot inject commands.
    smtp_write_line(
        conn,
        &format!("MAIL FROM:<{}>", cfg.address),
        "SMTP MAIL FROM",
    )?;
    let reply = read_smtp_reply(conn, "SMTP MAIL FROM")?;
    smtp_expect(&reply, &[250], "SMTP MAIL FROM")?;

    smtp_write_line(conn, &format!("RCPT TO:<{to}>"), "SMTP RCPT TO")?;
    let reply = read_smtp_reply(conn, "SMTP RCPT TO")?;
    smtp_expect(&reply, &[250, 251], "SMTP RCPT TO")?;

    smtp_write_line(conn, "DATA", "SMTP DATA")?;
    let reply = read_smtp_reply(conn, "SMTP DATA")?;
    smtp_expect(&reply, &[354], "SMTP DATA")?;

    // 5. Message body (already CRLF-normalized, dot-stuffed and terminated by `.\r\n`).
    conn.write_all(wire, "SMTP DATA 内容")?;
    conn.flush("SMTP DATA 内容")?;
    let reply = read_smtp_reply(conn, "SMTP DATA 结束")?;
    if reply.code != 250 {
        return Err(format!(
            "协议错误：SMTP 服务器拒收邮件内容：{}",
            reply.summary()
        ));
    }

    // 6. QUIT is best effort; success is determined solely by the accepted DATA above.
    smtp_quit(conn);
    Ok(())
}

/// Send one RFC 5322 message. Adds dot-stuffing and CRLF normalization if needed.
pub fn send_mail(cfg: &TransportConfig, to: &str, raw_message: &[u8]) -> Result<(), String> {
    validate_credentials(&cfg.login, &cfg.password)?;
    validate_mailbox(&cfg.address, "发件人")?;
    validate_mailbox(to, "收件人")?;
    let security = parse_security(&cfg.smtp_security, "SMTP")?;
    validate_host(&cfg.smtp_host, "SMTP")?;
    if raw_message.len() > MAX_SEND_MESSAGE {
        return Err(format!(
            "邮件内容过大（{} 字节，上限 {} 字节），已取消发送",
            raw_message.len(),
            MAX_SEND_MESSAGE
        ));
    }
    let wire = build_smtp_data(raw_message);
    let mut conn = Conn::connect(&cfg.smtp_host, cfg.smtp_port, security, "SMTP")?;
    match smtp_send_over_conn(&mut conn, cfg, security, to, &wire) {
        Ok(()) => Ok(()),
        Err(err) => {
            // Politely close protocol/auth failures; skip when the transport itself is broken.
            let transport_broken = err.starts_with("网络错误")
                || err.starts_with("超时")
                || err.starts_with("TLS 错误");
            if !transport_broken {
                smtp_quit(&mut conn);
            }
            Err(redact_secrets(&err, &smtp_secret_variants(cfg)))
        }
    }
}

// ---------------------------------------------------------------------------
// IMAP
// ---------------------------------------------------------------------------

fn validate_imap_date(date: &str) -> Result<(), String> {
    if date.is_empty()
        || date.len() > 32
        || !date.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(format!(
            "协议错误：IMAP 搜索日期格式非法：{date:?}（应为 dd-Mon-yyyy，例如 22-Dec-2026，且只能包含字母、数字和连字符）"
        ));
    }
    Ok(())
}

fn validate_uid(uid: u64, what: &str) -> Result<(), String> {
    if uid == 0 {
        Err(format!("协议错误：IMAP {what} 的 UID 必须 >= 1"))
    } else {
        Ok(())
    }
}

/// Encode one IMAP quoted-string: escape `\` and `"`; reject control characters
/// (which cannot be represented in a quoted string).
fn quote_imap_string(value: &str, what: &str) -> Result<String, String> {
    if value.is_empty() {
        return Err(format!("认证失败：{what}为空"));
    }
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            c if c.is_control() => {
                return Err(format!(
                    "认证失败：{what}包含非法控制字符（换行、制表符等），无法安全发送"
                ))
            }
            c => out.push(c),
        }
    }
    out.push('"');
    Ok(out)
}

fn skip_imap_astring(input: &str) -> Option<&str> {
    let s = input.trim_start();
    if let Some(rest) = s.strip_prefix('"') {
        let mut escaped = false;
        for (i, ch) in rest.char_indices() {
            if escaped {
                escaped = false;
                continue;
            }
            match ch {
                '\\' => escaped = true,
                '"' => return Some(&rest[i + 1..]),
                _ => {}
            }
        }
        None
    } else {
        let end = s
            .find(|c: char| c.is_whitespace() || c == '(')
            .unwrap_or(s.len());
        if end == 0 {
            None
        } else {
            Some(&s[end..])
        }
    }
}

/// Parse `* STATUS [<mailbox>] (UIDVALIDITY n UIDNEXT m)`; the mailbox may be an atom
/// or a quoted string. Returns `(UIDVALIDITY, UIDNEXT)` only when both are present.
fn parse_status_line(line: &str) -> Option<(u64, u64)> {
    let trimmed = line.trim();
    let upper = trimmed.to_ascii_uppercase();
    if !(upper.starts_with("* STATUS")
        && (upper.len() == 8 || upper.as_bytes().get(8) == Some(&b' ')))
    {
        return None;
    }
    let rest = trimmed[8..].trim_start();
    let after_name = skip_imap_astring(rest)?;
    let after_name = after_name.trim_start().strip_prefix('(')?;
    let close = after_name.find(')')?;
    let inner = &after_name[..close];
    let tokens: Vec<&str> = inner.split_whitespace().collect();
    let mut uidvalidity: Option<u64> = None;
    let mut uidnext: Option<u64> = None;
    let mut i = 0;
    while i + 1 < tokens.len() {
        let key = tokens[i].to_ascii_uppercase();
        let value = tokens[i + 1].trim_matches('"');
        match key.as_str() {
            "UIDVALIDITY" => uidvalidity = value.parse::<u64>().ok(),
            "UIDNEXT" => uidnext = value.parse::<u64>().ok(),
            _ => {}
        }
        i += 2;
    }
    match (uidvalidity, uidnext) {
        (Some(v), Some(n)) => Some((v, n)),
        _ => None,
    }
}

/// Parse one `* SEARCH <uid>...` line. Returns `None` for other untagged lines
/// (including `* ESEARCH`); non-numeric tokens are ignored defensively.
fn parse_search_line(line: &str) -> Option<Vec<u64>> {
    let trimmed = line.trim();
    let upper = trimmed.to_ascii_uppercase();
    if !(upper.starts_with("* SEARCH")
        && (upper.len() == 8 || upper.as_bytes().get(8) == Some(&b' ')))
    {
        return None;
    }
    let rest = &trimmed[8..];
    Some(
        rest.split_whitespace()
            .filter_map(|tok| tok.parse::<u64>().ok())
            .collect(),
    )
}

/// Extract capabilities from `* CAPABILITY ...` lines and any `[CAPABILITY ...]`
/// response code (tagged OK or untagged). Normalized to uppercase and deduplicated.
fn scan_caps_line(line: &str, out: &mut Vec<String>) {
    let trimmed = line.trim();
    let upper = trimmed.to_ascii_uppercase();
    if let Some(rest) = upper.strip_prefix("* CAPABILITY") {
        if rest.is_empty() || rest.starts_with(' ') {
            // The prefix is ASCII, so byte index 12 is a char boundary in `trimmed`.
            for tok in trimmed[12..].split_whitespace() {
                let cap = tok
                    .trim_matches(|c| c == ']' || c == '=')
                    .to_ascii_uppercase();
                if !cap.is_empty() {
                    out.push(cap);
                }
            }
        }
    }
    let mut rest = trimmed;
    loop {
        let rest_upper = rest.to_ascii_uppercase();
        let Some(idx) = rest_upper.find("[CAPABILITY") else {
            break;
        };
        let after = &rest[idx + "[CAPABILITY".len()..];
        let after_trim = after.trim_start_matches(' ');
        let Some(end) = after_trim.find(']') else {
            break;
        };
        for tok in after_trim[..end].split_whitespace() {
            let cap = tok.trim_matches('=').to_ascii_uppercase();
            if !cap.is_empty() {
                out.push(cap);
            }
        }
        rest = &after_trim[end + 1..];
    }
}

fn extract_capabilities(outcome: &CommandOutcome) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in &outcome.untagged {
        for line in &item.lines {
            scan_caps_line(line, &mut out);
        }
    }
    for line in outcome.completion_text.lines() {
        scan_caps_line(line, &mut out);
    }
    out.sort();
    out.dedup();
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImapCompletion {
    Ok,
    No,
    Bad,
}

impl ImapCompletion {
    fn as_str(self) -> &'static str {
        match self {
            ImapCompletion::Ok => "OK",
            ImapCompletion::No => "NO",
            ImapCompletion::Bad => "BAD",
        }
    }
}

/// One complete server response (untagged `* ...` or tagged completion), which may
/// contain arbitrary literals. `lines` holds every text segment; `literals` holds the
/// literal payloads in order. Literal bytes are never decoded or split.
#[derive(Debug, Default)]
struct ImapResponseItem {
    lines: Vec<String>,
    literals: Vec<Vec<u8>>,
}

impl ImapResponseItem {
    fn first_line(&self) -> &str {
        self.lines.first().map(String::as_str).unwrap_or("")
    }

    fn text(&self) -> String {
        self.lines.join("\n")
    }

    /// True for `* <seq> FETCH (...)` responses.
    fn is_fetch(&self) -> bool {
        let mut it = self.first_line().split_whitespace();
        let star = it.next();
        let _seq = it.next();
        let keyword = it.next();
        star == Some("*")
            && keyword
                .map(|k| k.eq_ignore_ascii_case("FETCH"))
                .unwrap_or(false)
    }
}

#[derive(Debug)]
struct CommandOutcome {
    untagged: Vec<ImapResponseItem>,
    status: ImapCompletion,
    completion_text: String,
}

impl CommandOutcome {
    fn text(&self) -> String {
        let mut parts: Vec<String> = self.untagged.iter().map(|i| i.text()).collect();
        if !self.completion_text.is_empty() {
            parts.push(self.completion_text.clone());
        }
        parts.join("\n")
    }
}

/// Detect a literal marker at the end of an IMAP response line (`{123}`, `{123+}`,
/// `~{123}`) and return the byte count. Returns `None` if the line does not end with
/// a syntactically valid marker.
fn parse_literal_marker(line: &str) -> Option<usize> {
    let body = line.strip_suffix('}')?;
    let open = body.rfind('{')?;
    let digits = body[open + 1..].trim_end_matches('+');
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    match digits.parse::<usize>() {
        Ok(n) => Some(n),
        // Absurdly large count: report a value that will trip the per-command limit.
        Err(_) => Some(usize::MAX),
    }
}

/// Read one complete IMAP response item: text lines plus any literals. After a literal
/// the remainder of the same logical line is read as another line segment; the item
/// ends at the first line segment that does not end with a literal marker.
fn read_imap_item(
    conn: &mut Conn,
    max_literal: usize,
    label: &str,
) -> Result<ImapResponseItem, String> {
    let mut lines: Vec<String> = Vec::new();
    let mut literals: Vec<Vec<u8>> = Vec::new();
    let mut total_text = 0usize;
    let mut total_literal = 0usize;
    loop {
        let raw = conn.read_line(IMAP_MAX_LINE, label)?;
        let line = String::from_utf8_lossy(&raw).into_owned();
        total_text = total_text.saturating_add(line.len());
        if total_text > IMAP_MAX_TEXT {
            return Err(format!(
                "协议错误：IMAP {label}：服务器响应文本超过上限（{IMAP_MAX_TEXT} 字节），已中止读取"
            ));
        }
        match parse_literal_marker(&line) {
            Some(n) => {
                let cumulative = total_literal.saturating_add(n);
                if n > max_literal || cumulative > max_literal {
                    return Err(format!(
                        "协议错误：IMAP {label}：服务器返回的 literal 过大（本次 {n} 字节，累计 {cumulative} 字节，超过本命令上限 {max_literal} 字节），已中止读取以避免内存耗尽"
                    ));
                }
                let data = conn.read_exact(n, &format!("IMAP {label} literal"))?;
                total_literal = cumulative;
                literals.push(data);
                lines.push(line);
                // The rest of the logical line follows the literal.
                continue;
            }
            None => {
                lines.push(line);
                break;
            }
        }
    }
    Ok(ImapResponseItem { lines, literals })
}

/// Pick the largest literal among untagged FETCH responses (usually there is exactly
/// one; taking the largest is robust against servers that also return flag/section
/// literals).
fn pick_fetch_literal(outcome: &CommandOutcome, uid: u64, what: &str) -> Result<Vec<u8>, String> {
    let mut best: Option<&Vec<u8>> = None;
    for item in &outcome.untagged {
        if !item.is_fetch() {
            continue;
        }
        for literal in &item.literals {
            if best.map_or(true, |b| literal.len() > b.len()) {
                best = Some(literal);
            }
        }
    }
    match best {
        Some(literal) => Ok(literal.clone()),
        None => Err(format!(
            "协议错误：IMAP 获取{what}失败（UID {uid}）：服务器响应中没有 literal（邮件可能不存在或已被删除）：{}",
            snippet(&outcome.text(), ERROR_SNIPPET_CHARS)
        )),
    }
}

/// One IMAP session (login + SELECT INBOX + optional RFC 2971 ID), reused for a sync pass.
pub struct ImapSession {
    conn: Conn,
    next_tag: u32,
}

impl ImapSession {
    pub fn connect(cfg: &TransportConfig) -> Result<Self, String> {
        // Redact the password defensively if a server echoes it back in an error response.
        Self::connect_inner(cfg)
            .map_err(|err| redact_secrets(&err, &imap_secret_variants(&cfg.password)))
    }

    fn connect_inner(cfg: &TransportConfig) -> Result<Self, String> {
        validate_credentials(&cfg.login, &cfg.password)?;
        let security = parse_security(&cfg.imap_security, "IMAP")?;
        let mut conn = Conn::connect(&cfg.imap_host, cfg.imap_port, security, "IMAP")?;

        // 1. Greeting: `* OK ...` (or `* PREAUTH`). `* BYE` means the server refused us.
        let greeting_raw = conn.read_line(IMAP_MAX_LINE, "IMAP 问候")?;
        let greeting = String::from_utf8_lossy(&greeting_raw).into_owned();
        let greeting_upper = greeting.trim_start().to_ascii_uppercase();
        let preauth = if greeting_upper.starts_with("* OK") {
            false
        } else if greeting_upper.starts_with("* PREAUTH") {
            true
        } else if greeting_upper.starts_with("* BYE") {
            return Err(format!(
                "协议错误：IMAP 服务器拒绝连接：{}",
                snippet(&greeting, ERROR_SNIPPET_CHARS)
            ));
        } else {
            return Err(format!(
                "协议错误：IMAP 问候格式无效（应以 * OK 开头）：{}",
                snippet(&greeting, ERROR_SNIPPET_CHARS)
            ));
        };

        let mut session = ImapSession { conn, next_tag: 1 };

        // 2. Read capabilities before STARTTLS (and to detect ID after login).
        let pre_caps = session.capability()?;

        // 3. STARTTLS: upgrade, then re-read capabilities over TLS.
        if security == Security::StartTls {
            // Fail fast when STARTTLS is not advertised: some servers (notably
            // imap.qq.com:143) accept the command and never answer, which would only
            // surface as a 30s timeout. Guide the user to the implicit-TLS port instead.
            if !pre_caps.iter().any(|c| c == "STARTTLS") {
                return Err(format!(
                    "协议错误：IMAP 服务器未声明 STARTTLS 能力，无法使用 starttls 模式（QQ/163 等邮箱建议直接使用 ssl/993；当前服务器能力：{}）",
                    snippet(&pre_caps.join(" "), 200)
                ));
            }
            let outcome = session.run_command("STARTTLS", SMALL_LITERAL_LIMIT, "STARTTLS")?;
            if outcome.status != ImapCompletion::Ok {
                return Err(format!(
                    "协议错误：IMAP STARTTLS 失败：服务器返回 {}：{}（服务器可能不支持 STARTTLS，或端口/安全模式不匹配；IMAPS 请改用 ssl/993，明文测试才用 none）",
                    outcome.status.as_str(),
                    snippet(&outcome.text(), ERROR_SNIPPET_CHARS)
                ));
            }
            session.conn.upgrade_tls(&cfg.imap_host, "IMAP")?;
            let _ = session.capability()?;
        }

        // 4. LOGIN (quoted-string escaped; password never logged).
        if !preauth {
            session.login(&cfg.login, &cfg.password)?;
        }

        // 5. Post-login CAPABILITY; send RFC 2971 ID before SELECT when advertised.
        let caps = session.capability()?;
        if caps.iter().any(|c| c == "ID") {
            session.send_id()?;
        }

        // 6. SELECT INBOX.
        session.select_inbox()?;
        Ok(session)
    }

    /// (UIDVALIDITY, UIDNEXT)
    pub fn mailbox_status(&mut self) -> Result<(u64, u64), String> {
        let outcome = self.run_ok(
            "STATUS \"INBOX\" (UIDVALIDITY UIDNEXT)",
            SMALL_LITERAL_LIMIT,
            "STATUS",
        )?;
        for item in &outcome.untagged {
            for line in &item.lines {
                if let Some(pair) = parse_status_line(line) {
                    return Ok(pair);
                }
            }
        }
        Err(format!(
            "协议错误：IMAP STATUS 响应中没有 UIDVALIDITY/UIDNEXT：{}",
            snippet(&outcome.text(), ERROR_SNIPPET_CHARS)
        ))
    }

    /// `UID SEARCH SINCE <dd-Mon-yyyy>` (date is supplied in IMAP format).
    pub fn search_since(&mut self, since_imap_date: &str) -> Result<Vec<u64>, String> {
        validate_imap_date(since_imap_date)?;
        let command = format!("UID SEARCH SINCE {since_imap_date}");
        self.run_search(&command, "SEARCH SINCE")
    }

    /// `UID SEARCH UID <first_uid>:*`; callers must filter out any UID below `first_uid`.
    pub fn search_uids_from(&mut self, first_uid: u64) -> Result<Vec<u64>, String> {
        if first_uid == 0 {
            return Err("协议错误：IMAP 搜索起始 UID 必须 >= 1".into());
        }
        let command = format!("UID SEARCH UID {first_uid}:*");
        self.run_search(&command, "SEARCH UID")
    }

    /// Fetch only the headers needed for filtering (From/Subject/Date/Message-ID, auto-reply
    /// markers and our own X-BoxFuture marker) using BODY.PEEK.
    pub fn fetch_headers(&mut self, uid: u64) -> Result<Vec<u8>, String> {
        validate_uid(uid, "获取邮件头")?;
        let command = format!(
            "UID FETCH {uid} (BODY.PEEK[HEADER.FIELDS (FROM SUBJECT DATE MESSAGE-ID AUTO-SUBMITTED X-BOXFUTURE PRECEDENCE X-AUTOREPLY X-AUTORESPOND)])"
        );
        let label = format!("FETCH headers UID {uid}");
        let outcome = self.run_ok(&command, HEADER_LITERAL_LIMIT, &label)?;
        pick_fetch_literal(&outcome, uid, "邮件头")
    }

    /// Fetch the full raw message using BODY.PEEK[].
    pub fn fetch_message(&mut self, uid: u64) -> Result<Vec<u8>, String> {
        validate_uid(uid, "获取邮件")?;
        let command = format!("UID FETCH {uid} (BODY.PEEK[])");
        let label = format!("FETCH message UID {uid}");
        let outcome = self.run_ok(&command, MESSAGE_LITERAL_LIMIT, &label)?;
        pick_fetch_literal(&outcome, uid, "邮件")
    }

    pub fn logout(&mut self) {
        let tag = format!("A{:03}", self.next_tag);
        self.next_tag = self.next_tag.saturating_add(1);
        let _ = self.conn.set_read_timeout(Some(GOODBYE_TIMEOUT));
        let wire = format!("{tag} LOGOUT\r\n");
        if self.conn.write_all(wire.as_bytes(), "IMAP LOGOUT").is_ok()
            && self.conn.flush("IMAP LOGOUT").is_ok()
        {
            let _ = self.read_command_response(&tag, "IMAP LOGOUT", SMALL_LITERAL_LIMIT);
        }
        self.conn.close();
    }

    // ----- internal protocol helpers -----

    fn login(&mut self, login: &str, password: &str) -> Result<(), String> {
        let q_login = quote_imap_string(login, "登录名")?;
        let q_password = quote_imap_string(password, "密码/授权码")?;
        let command = format!("LOGIN {q_login} {q_password}");
        let outcome = self.run_command(&command, SMALL_LITERAL_LIMIT, "LOGIN")?;
        match outcome.status {
            ImapCompletion::Ok => Ok(()),
            ImapCompletion::No => Err(format!(
                "认证失败：IMAP 登录被服务器拒绝（账号或密码/授权码可能不正确）：服务器返回 NO：{}（163/126/QQ/Gmail 等通常需要开启 IMAP 并使用客户端授权码，而非网页登录密码）",
                snippet(&outcome.text(), ERROR_SNIPPET_CHARS)
            )),
            ImapCompletion::Bad => Err(format!(
                "协议错误：IMAP LOGIN 命令被服务器拒绝：服务器返回 BAD：{}",
                snippet(&outcome.text(), ERROR_SNIPPET_CHARS)
            )),
        }
    }

    fn capability(&mut self) -> Result<Vec<String>, String> {
        let outcome = self.run_command("CAPABILITY", SMALL_LITERAL_LIMIT, "CAPABILITY")?;
        if outcome.status != ImapCompletion::Ok {
            return Err(format!(
                "协议错误：IMAP CAPABILITY 失败：服务器返回 {}：{}",
                outcome.status.as_str(),
                snippet(&outcome.text(), ERROR_SNIPPET_CHARS)
            ));
        }
        Ok(extract_capabilities(&outcome))
    }

    /// RFC 2971 ID. 163/126 require this before SELECT; if the server advertises ID but
    /// rejects the command, surface a clear error rather than continuing blindly.
    fn send_id(&mut self) -> Result<(), String> {
        let command = "ID (\"name\" \"boxfuture\" \"version\" \"0.5.0\" \"vendor\" \"boxfuture\" \"support-email\" \"boxfuture@localhost\")";
        let outcome = self.run_command(command, SMALL_LITERAL_LIMIT, "ID")?;
        match outcome.status {
            ImapCompletion::Ok => Ok(()),
            ImapCompletion::No | ImapCompletion::Bad => Err(format!(
                "协议错误：IMAP 服务器声明支持 ID（RFC 2971）却拒绝了 ID 命令：服务器返回 {}：{}（网易 163/126 邮箱要求先成功发送 ID；请确认服务器实现与账号状态）",
                outcome.status.as_str(),
                snippet(&outcome.text(), ERROR_SNIPPET_CHARS)
            )),
        }
    }

    fn select_inbox(&mut self) -> Result<(), String> {
        let outcome = self.run_command("SELECT \"INBOX\"", SMALL_LITERAL_LIMIT, "SELECT INBOX")?;
        match outcome.status {
            ImapCompletion::Ok => Ok(()),
            status => {
                let text = outcome.text();
                let mut msg = format!(
                    "协议错误：IMAP SELECT \"INBOX\" 失败：服务器返回 {}：{}",
                    status.as_str(),
                    snippet(&text, ERROR_SNIPPET_CHARS)
                );
                if text.to_ascii_lowercase().contains("unsafe login") {
                    msg.push_str("（服务器提示 Unsafe Login：网易 163/126 邮箱需要先发送 RFC 2971 ID 并使用客户端授权码；若已发送 ID，请确认使用的是授权码且账号已开启 IMAP）");
                } else {
                    msg.push_str("（请确认账号已开启 IMAP 服务并使用客户端授权码；部分邮箱首次使用需在网页端开启 IMAP）");
                }
                Err(msg)
            }
        }
    }

    fn run_search(&mut self, command: &str, label: &str) -> Result<Vec<u64>, String> {
        let outcome = self.run_ok(command, SMALL_LITERAL_LIMIT, label)?;
        let mut found = false;
        let mut uids: Vec<u64> = Vec::new();
        for item in &outcome.untagged {
            for line in &item.lines {
                if let Some(mut part) = parse_search_line(line) {
                    found = true;
                    uids.append(&mut part);
                }
            }
        }
        if !found {
            return Err(format!(
                "协议错误：IMAP {label} 响应中没有 * SEARCH 结果行：{}",
                snippet(&outcome.text(), ERROR_SNIPPET_CHARS)
            ));
        }
        uids.sort_unstable();
        uids.dedup();
        Ok(uids)
    }

    fn run_ok(
        &mut self,
        command: &str,
        max_literal: usize,
        label: &str,
    ) -> Result<CommandOutcome, String> {
        let outcome = self.run_command(command, max_literal, label)?;
        if outcome.status == ImapCompletion::Ok {
            Ok(outcome)
        } else {
            Err(format!(
                "协议错误：IMAP {label} 失败：服务器返回 {}：{}",
                outcome.status.as_str(),
                snippet(&outcome.text(), ERROR_SNIPPET_CHARS)
            ))
        }
    }

    fn run_command(
        &mut self,
        command: &str,
        max_literal: usize,
        label: &str,
    ) -> Result<CommandOutcome, String> {
        let tag = format!("A{:03}", self.next_tag);
        self.next_tag = self.next_tag.saturating_add(1);
        let mut wire = Vec::with_capacity(tag.len() + command.len() + 3);
        wire.extend_from_slice(tag.as_bytes());
        wire.push(b' ');
        wire.extend_from_slice(command.as_bytes());
        wire.extend_from_slice(b"\r\n");
        self.conn.write_all(&wire, label)?;
        self.conn.flush(label)?;
        self.read_command_response(&tag, label, max_literal)
    }

    /// Read untagged responses until the tagged `OK`/`NO`/`BAD` completion for `tag`.
    fn read_command_response(
        &mut self,
        tag: &str,
        label: &str,
        max_literal: usize,
    ) -> Result<CommandOutcome, String> {
        let mut untagged: Vec<ImapResponseItem> = Vec::new();
        loop {
            let item = read_imap_item(&mut self.conn, max_literal, label)?;
            let first = item.first_line().to_string();
            if first.starts_with('*') {
                if untagged.len() >= IMAP_MAX_RESPONSES {
                    return Err(format!(
                        "协议错误：IMAP {label}：服务器在完成命令前返回了超过 {IMAP_MAX_RESPONSES} 条响应，已中止"
                    ));
                }
                untagged.push(item);
                continue;
            }
            if first.starts_with('+') {
                return Err(format!(
                    "协议错误：IMAP {label}：收到意外的续传请求（{}），当前命令不支持续传",
                    snippet(&first, 120)
                ));
            }
            if let Some(rest) = first.strip_prefix(tag) {
                if rest.is_empty() || rest.starts_with(' ') || rest.starts_with('\t') {
                    let status_word = rest
                        .trim_start()
                        .split_whitespace()
                        .next()
                        .unwrap_or("")
                        .to_ascii_uppercase();
                    let status = match status_word.as_str() {
                        "OK" => ImapCompletion::Ok,
                        "NO" => ImapCompletion::No,
                        "BAD" => ImapCompletion::Bad,
                        _ => {
                            return Err(format!(
                                "协议错误：IMAP {label}：无法识别的服务器完成响应：{}",
                                snippet(&item.text(), 300)
                            ))
                        }
                    };
                    return Ok(CommandOutcome {
                        untagged,
                        status,
                        completion_text: item.text(),
                    });
                }
            }
            return Err(format!(
                "协议错误：IMAP {label}：收到与命令标签（{tag}）不匹配的响应：{}",
                snippet(&first, 300)
            ));
        }
    }
}

impl Drop for ImapSession {
    fn drop(&mut self) {
        // Best effort only: do not block in Drop waiting for a server goodbye.
        // Call `logout()` explicitly for a clean protocol shutdown.
        self.conn.close();
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------
//
// All protocol tests run the real `send_mail` / `ImapSession` against in-process
// TCP mock servers (no external Python, no network). TLS is exercised by the
// handshake-failure test; a successful TLS handshake would need a trusted test
// certificate and is covered by the manual 163/Gmail probe described in the
// delivery notes rather than by an always-on test.

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, ErrorKind};
    use std::net::{TcpListener, TcpStream};
    use std::thread;
    use std::time::{Duration, Instant};

    const TEST_LOGIN: &str = "tester@example.com";
    /// Includes spaces, quotes, backslashes and non-ASCII bytes on purpose.
    const TEST_PASSWORD: &str = "p@ss w0rd!\"\\中文";

    fn cfg_for(
        smtp_port: u16,
        smtp_security: &str,
        imap_port: u16,
        imap_security: &str,
    ) -> TransportConfig {
        TransportConfig {
            address: "tester@example.com".to_string(),
            login: TEST_LOGIN.to_string(),
            password: TEST_PASSWORD.to_string(),
            smtp_host: "127.0.0.1".to_string(),
            smtp_port,
            smtp_security: smtp_security.to_string(),
            imap_host: "127.0.0.1".to_string(),
            imap_port,
            imap_security: imap_security.to_string(),
        }
    }

    /// Bind an ephemeral loopback listener and run `f` on the first accepted connection.
    /// The accept loop is bounded so a client-side failure cannot hang `join()`.
    fn spawn_server<F, T>(f: F) -> (u16, thread::JoinHandle<Option<T>>)
    where
        F: FnOnce(TcpStream) -> T + Send + 'static,
        T: Send + 'static,
    {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind mock listener");
        let port = listener.local_addr().expect("mock local addr").port();
        listener
            .set_nonblocking(true)
            .expect("nonblocking mock listener");
        let handle = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                match listener.accept() {
                    Ok((stream, _)) => {
                        stream.set_nonblocking(false).expect("blocking mock stream");
                        stream
                            .set_read_timeout(Some(Duration::from_secs(5)))
                            .expect("mock read timeout");
                        stream
                            .set_write_timeout(Some(Duration::from_secs(5)))
                            .expect("mock write timeout");
                        return Some(f(stream));
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        if Instant::now() >= deadline {
                            return None;
                        }
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return None,
                }
            }
        });
        (port, handle)
    }

    /// Write in tiny chunks to exercise partial reads in the client (SIMD of TCP).
    fn write_chunks(stream: &mut TcpStream, bytes: &[u8], chunked: bool) {
        if chunked {
            for chunk in bytes.chunks(7) {
                stream.write_all(chunk).expect("mock chunk write");
                stream.flush().expect("mock chunk flush");
                thread::sleep(Duration::from_millis(1));
            }
        } else {
            stream.write_all(bytes).expect("mock write");
            stream.flush().expect("mock flush");
        }
    }

    fn decode_b64(text: &str) -> String {
        BASE64
            .decode(text)
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default()
    }

    /// `ImapSession` intentionally has no `Debug` impl (it owns a live socket), so
    /// tests use this instead of `Result::expect_err`.
    fn imap_connect_err(cfg: &TransportConfig) -> String {
        match ImapSession::connect(cfg) {
            Ok(_) => panic!("expected IMAP connect to fail, but it succeeded"),
            Err(err) => err,
        }
    }

    /// Decode `AUTH PLAIN` payload `\0login\0password`.
    fn decode_plain(token: &str) -> Option<(String, String)> {
        let raw = BASE64.decode(token).ok()?;
        if raw.first() != Some(&0) {
            return None;
        }
        let parts: Vec<&[u8]> = raw[1..].split(|&b| b == 0).collect();
        if parts.len() != 2 {
            return None;
        }
        Some((
            String::from_utf8_lossy(parts[0]).into_owned(),
            String::from_utf8_lossy(parts[1]).into_owned(),
        ))
    }

    // ----- SMTP mock -----

    #[derive(Debug, Default)]
    struct SmtpCapture {
        /// Full command lines in arrival order (EHLO, AUTH, MAIL, RCPT, DATA, QUIT...).
        commands: Vec<String>,
        /// Raw AUTH payload lines (tokens or base64 username/password).
        auth_continuations: Vec<String>,
        /// Message bytes received between `DATA` and the `.\r\n` terminator (dot-stuffing intact).
        data_wire: Vec<u8>,
        saw_quit: bool,
    }

    struct SmtpMock {
        login: &'static str,
        password: &'static str,
        /// Value advertised in the EHLO `AUTH` line, e.g. "PLAIN LOGIN", "LOGIN", "".
        mechanisms: &'static str,
        /// If true, reply 334 to the initial `AUTH PLAIN <token>` and accept the token next.
        plain_challenge: bool,
        /// If true, echo the attempted AUTH PLAIN credential in the 535 reply (to test redaction).
        echo_attempted_secret: bool,
        reject_starttls: bool,
        advertise_starttls: bool,
        chunked: bool,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum AuthState {
        None,
        PlainToken,
        LoginUser,
        LoginPass,
    }

    const SMTP_235: &[u8] = b"235 2.7.0 Authentication successful\r\n";
    const SMTP_535: &[u8] = b"535 5.7.8 Authentication failed\r\n";

    fn mock_smtp(stream: TcpStream, mock: SmtpMock) -> SmtpCapture {
        let mut reader = BufReader::new(stream.try_clone().expect("clone smtp stream"));
        let mut writer = stream;
        let mut cap = SmtpCapture::default();
        let mut auth_state = AuthState::None;
        let mut data_mode = false;
        write_chunks(&mut writer, b"220 mock.local ESMTP ready\r\n", mock.chunked);

        loop {
            let mut raw = Vec::new();
            let n = reader.read_until(b'\n', &mut raw).expect("mock smtp read");
            if n == 0 {
                break;
            }
            if data_mode {
                if raw == b".\r\n" || raw == b".\n" {
                    data_mode = false;
                    write_chunks(&mut writer, b"250 2.0.0 queued\r\n", mock.chunked);
                } else {
                    cap.data_wire.extend_from_slice(&raw);
                }
                continue;
            }
            let line = String::from_utf8_lossy(&raw)
                .trim_end_matches(|c| c == '\r' || c == '\n')
                .to_string();
            if auth_state != AuthState::None {
                cap.auth_continuations.push(line.clone());
                match auth_state {
                    AuthState::PlainToken => {
                        auth_state = AuthState::None;
                        let ok = decode_plain(&line)
                            .map_or(false, |(l, p)| l == mock.login && p == mock.password);
                        let failure: Vec<u8> = if mock.echo_attempted_secret {
                            let attempted = decode_plain(&line).map(|(_, p)| p).unwrap_or_default();
                            format!(
                                "535 5.7.8 Authentication failed for {attempted} (token {line})\r\n"
                            )
                            .into_bytes()
                        } else {
                            SMTP_535.to_vec()
                        };
                        write_chunks(
                            &mut writer,
                            if ok { SMTP_235 } else { failure.as_slice() },
                            mock.chunked,
                        );
                    }
                    AuthState::LoginUser => {
                        if decode_b64(&line) == mock.login {
                            auth_state = AuthState::LoginPass;
                            write_chunks(&mut writer, b"334 UGFzc3dvcmQ6\r\n", mock.chunked);
                        } else {
                            auth_state = AuthState::None;
                            write_chunks(&mut writer, SMTP_535, mock.chunked);
                        }
                    }
                    AuthState::LoginPass => {
                        auth_state = AuthState::None;
                        let ok = decode_b64(&line) == mock.password;
                        write_chunks(
                            &mut writer,
                            if ok { SMTP_235 } else { SMTP_535 },
                            mock.chunked,
                        );
                    }
                    AuthState::None => {}
                }
                continue;
            }

            cap.commands.push(line.clone());
            let upper = line.to_ascii_uppercase();
            if upper.starts_with("EHLO ") {
                let mut reply = format!("250-mock.local\r\n250-AUTH {}\r\n", mock.mechanisms);
                if mock.advertise_starttls {
                    reply.push_str("250-STARTTLS\r\n");
                }
                reply.push_str("250-8BITMIME\r\n250 SIZE 10485760\r\n");
                write_chunks(&mut writer, reply.as_bytes(), mock.chunked);
            } else if upper == "STARTTLS" {
                if mock.reject_starttls {
                    write_chunks(
                        &mut writer,
                        b"454 4.7.0 TLS not available at this time\r\n",
                        mock.chunked,
                    );
                } else {
                    // A successful TLS handshake is not implemented in this plain mock.
                    write_chunks(
                        &mut writer,
                        b"454 4.7.0 TLS mock not available\r\n",
                        mock.chunked,
                    );
                }
            } else if upper.starts_with("AUTH PLAIN ") {
                let token = line[11..].to_string();
                if mock.plain_challenge {
                    cap.auth_continuations.push(token);
                    auth_state = AuthState::PlainToken;
                    write_chunks(&mut writer, b"334 \r\n", mock.chunked);
                } else {
                    let ok = decode_plain(&token)
                        .map_or(false, |(l, p)| l == mock.login && p == mock.password);
                    let failure: Vec<u8> = if mock.echo_attempted_secret {
                        let attempted = decode_plain(&token).map(|(_, p)| p).unwrap_or_default();
                        format!(
                            "535 5.7.8 Authentication failed for {attempted} (token {token})\r\n"
                        )
                        .into_bytes()
                    } else {
                        SMTP_535.to_vec()
                    };
                    cap.auth_continuations.push(token);
                    write_chunks(
                        &mut writer,
                        if ok { SMTP_235 } else { failure.as_slice() },
                        mock.chunked,
                    );
                }
            } else if upper == "AUTH LOGIN" {
                auth_state = AuthState::LoginUser;
                write_chunks(&mut writer, b"334 VXNlcm5hbWU6\r\n", mock.chunked);
            } else if upper.starts_with("MAIL FROM:") {
                write_chunks(&mut writer, b"250 2.1.0 OK\r\n", mock.chunked);
            } else if upper.starts_with("RCPT TO:") {
                write_chunks(&mut writer, b"250 2.1.5 OK\r\n", mock.chunked);
            } else if upper == "DATA" {
                data_mode = true;
                write_chunks(
                    &mut writer,
                    b"354 End data with <CR><LF>.<CR><LF>\r\n",
                    mock.chunked,
                );
            } else if upper == "QUIT" {
                cap.saw_quit = true;
                write_chunks(&mut writer, b"221 2.0.0 Bye\r\n", mock.chunked);
                break;
            } else {
                write_chunks(&mut writer, b"500 5.5.1 Unknown command\r\n", mock.chunked);
            }
        }
        cap
    }

    fn smtp_mock_plain() -> SmtpMock {
        SmtpMock {
            login: TEST_LOGIN,
            password: TEST_PASSWORD,
            mechanisms: "PLAIN LOGIN",
            plain_challenge: false,
            echo_attempted_secret: false,
            reject_starttls: false,
            advertise_starttls: true,
            chunked: false,
        }
    }

    // ----- IMAP mock -----

    const HEADER_LITERAL: &[u8] = b"From: \"A ) B\" <sender@example.com>\r\nSubject: [BF1] spot ) {123} test\r\nDate: Tue, 22 Dec 2026 20:15:00 +0800\r\nMessage-ID: <abc123@example.com>\r\nAuto-Submitted: no\r\nX-BoxFuture: token=xyz\r\n\r\n";
    const MESSAGE_LITERAL: &[u8] = b"From: sender@example.com\r\nTo: tester@example.com\r\nSubject: [BF1] raw {10}\r\nMessage-ID: <raw-25@example.com>\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nline with ) and {10} and )\r\n.\r\n..dots\r\n\x00\xff\xfe binary\r\n";
    const ID_COMMAND_ARGS: &str = "(\"name\" \"boxfuture\" \"version\" \"0.5.0\" \"vendor\" \"boxfuture\" \"support-email\" \"boxfuture@localhost\")";

    #[derive(Debug, Default)]
    struct ImapCapture {
        commands: Vec<String>,
        login_args: Option<(String, String)>,
        id_command: Option<String>,
        status_command: Option<String>,
        search_commands: Vec<String>,
        fetch_commands: Vec<String>,
        logged_in: bool,
        selected: bool,
        logged_out: bool,
    }

    #[derive(Debug, Clone, Copy)]
    struct ImapMock {
        advertise_id: bool,
        reject_id: bool,
        require_id_before_select: bool,
        echo_password_on_login_failure: bool,
        advertise_starttls: bool,
        status_quoted: bool,
        chunked: bool,
    }

    impl Default for ImapMock {
        fn default() -> Self {
            Self {
                advertise_id: true,
                reject_id: false,
                require_id_before_select: true,
                echo_password_on_login_failure: false,
                advertise_starttls: false,
                status_quoted: true,
                chunked: false,
            }
        }
    }

    /// Parse one quoted-string at the start of `s`; returns (value, remainder).
    fn parse_quoted(s: &str) -> Option<(String, &str)> {
        let mut chars = s.char_indices();
        if !matches!(chars.next(), Some((_, '"'))) {
            return None;
        }
        let mut out = String::new();
        let mut escaped = false;
        for (i, ch) in chars {
            if escaped {
                out.push(ch);
                escaped = false;
                continue;
            }
            match ch {
                '\\' => escaped = true,
                '"' => return Some((out, &s[i + 1..])),
                c => out.push(c),
            }
        }
        None
    }

    fn parse_login_args(args: &str) -> Option<(String, String)> {
        let (user, rest) = parse_quoted(args)?;
        let (pass, tail) = parse_quoted(rest.trim_start())?;
        if tail.trim().is_empty() {
            Some((user, pass))
        } else {
            None
        }
    }

    fn mock_imap(stream: TcpStream, mock: ImapMock) -> ImapCapture {
        let mut reader = BufReader::new(stream.try_clone().expect("clone imap stream"));
        let mut writer = stream;
        let mut cap = ImapCapture::default();
        let mut logged_in = false;
        let mut seen_id = false;

        write_chunks(
            &mut writer,
            b"* OK [CAPABILITY IMAP4rev1 ID] mock IMAP ready\r\n",
            mock.chunked,
        );

        loop {
            let mut raw = Vec::new();
            let n = reader.read_until(b'\n', &mut raw).expect("mock imap read");
            if n == 0 {
                break;
            }
            let line = String::from_utf8_lossy(&raw)
                .trim_end_matches(|c| c == '\r' || c == '\n')
                .to_string();
            cap.commands.push(line.clone());
            let Some((tag, command)) = line.split_once(' ') else {
                write_chunks(
                    &mut writer,
                    format!("{line} BAD malformed command\r\n").as_bytes(),
                    mock.chunked,
                );
                continue;
            };
            let (verb, args) = match command.split_once(' ') {
                Some((v, a)) => (v.to_ascii_uppercase(), a),
                None => (command.to_ascii_uppercase(), ""),
            };
            let mut reply: Vec<u8> = Vec::new();
            match verb.as_str() {
                "CAPABILITY" => {
                    let mut caps = String::from("IMAP4rev1 UIDPLUS ESEARCH");
                    if mock.advertise_id {
                        caps.push_str(" ID");
                    }
                    if mock.advertise_starttls {
                        caps.push_str(" STARTTLS");
                    }
                    reply.extend_from_slice(format!("* CAPABILITY {caps}\r\n").as_bytes());
                    reply
                        .extend_from_slice(format!("{tag} OK CAPABILITY completed\r\n").as_bytes());
                }
                "LOGIN" => match parse_login_args(args) {
                    Some((user, pass)) if user == TEST_LOGIN && pass == TEST_PASSWORD => {
                        logged_in = true;
                        cap.logged_in = true;
                        cap.login_args = Some((user, pass));
                        reply.extend_from_slice(format!("{tag} OK LOGIN completed\r\n").as_bytes());
                    }
                    other => {
                        let detail = match (&other, mock.echo_password_on_login_failure) {
                            (Some((_, pass)), true) => {
                                format!(" (attempted password: {pass})")
                            }
                            _ => String::new(),
                        };
                        cap.login_args = other;
                        reply.extend_from_slice(
                            format!(
                                "{tag} NO [AUTHENTICATIONFAILED] Invalid credentials{detail}\r\n"
                            )
                            .as_bytes(),
                        );
                    }
                },
                "ID" => {
                    cap.id_command = Some(args.to_string());
                    if mock.reject_id {
                        reply.extend_from_slice(
                            format!("{tag} NO [UNAVAILABLE] ID command rejected\r\n").as_bytes(),
                        );
                    } else {
                        reply.extend_from_slice(b"* ID (\"name\" \"boxfuture\")\r\n");
                        reply.extend_from_slice(format!("{tag} OK ID completed\r\n").as_bytes());
                        seen_id = true;
                    }
                }
                "SELECT" => {
                    if !logged_in {
                        reply.extend_from_slice(
                            format!("{tag} NO Not authenticated\r\n").as_bytes(),
                        );
                    } else if mock.require_id_before_select && !seen_id {
                        reply.extend_from_slice(
                            format!(
                                "{tag} NO [UNAVAILABLE] Unsafe Login. Please contact kefu@188.com for help\r\n"
                            )
                            .as_bytes(),
                        );
                    } else {
                        cap.selected = true;
                        reply.extend_from_slice(
                            b"* 12 EXISTS\r\n* 0 RECENT\r\n* OK [UIDVALIDITY 777] UIDs valid\r\n* OK [UIDNEXT 42] Predicted next UID\r\n* FLAGS (\\Seen \\Answered \\Flagged \\Deleted \\Draft)\r\n",
                        );
                        reply.extend_from_slice(
                            format!("{tag} OK [READ-WRITE] SELECT completed\r\n").as_bytes(),
                        );
                    }
                }
                "STATUS" => {
                    cap.status_command = Some(args.to_string());
                    let mailbox = if mock.status_quoted {
                        "\"INBOX\""
                    } else {
                        "INBOX"
                    };
                    reply.extend_from_slice(
                        format!("* STATUS {mailbox} (UIDVALIDITY 777 UIDNEXT 42)\r\n").as_bytes(),
                    );
                    reply.extend_from_slice(format!("{tag} OK STATUS completed\r\n").as_bytes());
                }
                "STARTTLS" => {
                    // The plain mock cannot perform a TLS handshake; the rejection path
                    // is exercised by advertising STARTTLS and answering NO.
                    reply.extend_from_slice(
                        format!("{tag} NO [UNAVAILABLE] STARTTLS not available\r\n").as_bytes(),
                    );
                }
                "UID" => {
                    let (sub, rest) = args.split_once(' ').unwrap_or((args, ""));
                    match sub.to_ascii_uppercase().as_str() {
                        "SEARCH" => {
                            cap.search_commands.push(rest.to_string());
                            let clean = rest.trim();
                            if clean.eq_ignore_ascii_case("SINCE 22-Dec-2026") {
                                // Includes an ESEARCH extension line that must be ignored.
                                reply.extend_from_slice(
                                    b"* SEARCH 5 9 12\r\n* ESEARCH (TAG \"mock\") UID COUNT 3\r\n",
                                );
                            } else if clean == "UID 20:*" {
                                // Multiple SEARCH lines must be merged.
                                reply.extend_from_slice(b"* SEARCH 25\r\n* SEARCH 30 33\r\n");
                            } else if clean.eq_ignore_ascii_case("SINCE 03-Jan-2000") {
                                // ESEARCH-only reply: no `* SEARCH` line at all.
                                reply
                                    .extend_from_slice(b"* ESEARCH (TAG \"mock\") UID COUNT 0\r\n");
                            } else {
                                // Empty result (also used for "UID 999:*").
                                reply.extend_from_slice(b"* SEARCH\r\n");
                            }
                            reply.extend_from_slice(
                                format!("{tag} OK SEARCH completed\r\n").as_bytes(),
                            );
                        }
                        "FETCH" => {
                            cap.fetch_commands.push(rest.to_string());
                            let uid: u64 = rest
                                .split_whitespace()
                                .next()
                                .and_then(|s| s.parse().ok())
                                .unwrap_or(0);
                            match uid {
                                12 => {
                                    reply.extend_from_slice(
                                        format!(
                                            "* 1 FETCH (UID 12 BODY[HEADER.FIELDS (FROM SUBJECT DATE MESSAGE-ID AUTO-SUBMITTED X-BOXFUTURE PRECEDENCE X-AUTOREPLY X-AUTORESPOND)] {{{}}}\r\n",
                                            HEADER_LITERAL.len()
                                        )
                                        .as_bytes(),
                                    );
                                    reply.extend_from_slice(HEADER_LITERAL);
                                    reply.extend_from_slice(b")\r\n");
                                    reply.extend_from_slice(
                                        format!("{tag} OK FETCH completed\r\n").as_bytes(),
                                    );
                                }
                                25 => {
                                    // Literal contains CRLF, `)`, `{10}`, `.` lines and binary bytes.
                                    reply.extend_from_slice(
                                        format!(
                                            "* 1 FETCH (UID 25 FLAGS (\\Seen) BODY[] {{{}}}\r\n",
                                            MESSAGE_LITERAL.len()
                                        )
                                        .as_bytes(),
                                    );
                                    reply.extend_from_slice(MESSAGE_LITERAL);
                                    reply.extend_from_slice(b")\r\n");
                                    reply.extend_from_slice(
                                        format!("{tag} OK FETCH completed\r\n").as_bytes(),
                                    );
                                }
                                30 => {
                                    // Two FETCH responses, each with a literal; the client
                                    // must pick the largest (the full message).
                                    reply.extend_from_slice(
                                        b"* 1 FETCH (UID 30 BODY[HEADER] {4}\r\nfake)\r\n",
                                    );
                                    reply.extend_from_slice(
                                        format!(
                                            "* 1 FETCH (UID 30 BODY[] {{{}}}\r\n",
                                            MESSAGE_LITERAL.len()
                                        )
                                        .as_bytes(),
                                    );
                                    reply.extend_from_slice(MESSAGE_LITERAL);
                                    reply.extend_from_slice(b")\r\n");
                                    reply.extend_from_slice(
                                        format!("{tag} OK FETCH completed\r\n").as_bytes(),
                                    );
                                }
                                999 => {
                                    // Existing UID without a literal: client must report an error.
                                    reply.extend_from_slice(b"* 1 FETCH (UID 999 FLAGS ())\r\n");
                                    reply.extend_from_slice(
                                        format!("{tag} OK FETCH completed\r\n").as_bytes(),
                                    );
                                }
                                100 => {
                                    // Oversized header literal: the client must refuse before
                                    // reading the payload. Send a partial payload and return.
                                    reply.extend_from_slice(
                                        format!(
                                            "* 1 FETCH (UID 100 BODY[HEADER.FIELDS (FROM)] {{{}}}\r\npartial data",
                                            HEADER_LITERAL_LIMIT + 1
                                        )
                                        .as_bytes(),
                                    );
                                    write_chunks(&mut writer, &reply, mock.chunked);
                                    return cap;
                                }
                                _ => {
                                    reply.extend_from_slice(
                                        format!("{tag} OK FETCH completed\r\n").as_bytes(),
                                    );
                                }
                            }
                        }
                        _ => {
                            reply.extend_from_slice(
                                format!("{tag} BAD unknown UID subcommand\r\n").as_bytes(),
                            );
                        }
                    }
                }
                "LOGOUT" => {
                    cap.logged_out = true;
                    reply.extend_from_slice(b"* BYE mock logging out\r\n");
                    reply.extend_from_slice(format!("{tag} OK LOGOUT completed\r\n").as_bytes());
                    write_chunks(&mut writer, &reply, mock.chunked);
                    break;
                }
                _ => {
                    reply.extend_from_slice(format!("{tag} BAD unknown command\r\n").as_bytes());
                }
            }
            write_chunks(&mut writer, &reply, mock.chunked);
        }
        cap
    }

    // ======================= SMTP tests =======================

    #[test]
    fn smtp_plain_auth_plain_roundtrip_with_dot_stuffing() {
        let mock = SmtpMock {
            chunked: true,
            ..smtp_mock_plain()
        };
        let (port, handle) = spawn_server(move |stream| mock_smtp(stream, mock));
        let cfg = cfg_for(port, "none", 0, "none");
        let to = "recipient+tag@example.org";
        let raw = b"From: tester@example.com\r\nTo: recipient+tag@example.org\r\nSubject: [BF1] spot\r\n\r\nline1\r\n.leading dot\r\n..two dots\r\n.\r\nbare LF\nbare CR\rend\r\n";
        send_mail(&cfg, to, raw).expect("send_mail should succeed");
        let cap = handle
            .join()
            .expect("mock SMTP thread panicked")
            .expect("mock SMTP never accepted a connection");

        assert_eq!(
            cap.commands.first().map(String::as_str),
            Some("EHLO boxfuture.local")
        );
        assert!(
            cap.commands
                .iter()
                .any(|c| c == "MAIL FROM:<tester@example.com>"),
            "commands: {:?}",
            cap.commands
        );
        assert!(
            cap.commands
                .iter()
                .any(|c| c == "RCPT TO:<recipient+tag@example.org>"),
            "commands: {:?}",
            cap.commands
        );
        assert!(cap.commands.iter().any(|c| c == "DATA"));
        assert!(cap.saw_quit, "best-effort QUIT should be sent");

        // AUTH PLAIN payload is exactly `\0login\0password`.
        let auth = cap
            .commands
            .iter()
            .find(|c| c.starts_with("AUTH PLAIN "))
            .expect("AUTH PLAIN command");
        let token = auth.strip_prefix("AUTH PLAIN ").unwrap();
        assert_eq!(
            decode_plain(token),
            Some((TEST_LOGIN.to_string(), TEST_PASSWORD.to_string()))
        );

        // Server saw CRLF-only line endings, dot-stuffed leading dots, and a complete body.
        let expected = b"From: tester@example.com\r\nTo: recipient+tag@example.org\r\nSubject: [BF1] spot\r\n\r\nline1\r\n..leading dot\r\n...two dots\r\n..\r\nbare LF\r\nbare CR\r\nend\r\n";
        assert_eq!(
            String::from_utf8_lossy(&cap.data_wire),
            String::from_utf8_lossy(expected)
        );
    }

    #[test]
    fn smtp_auth_plain_continues_on_334_challenge() {
        let mock = SmtpMock {
            mechanisms: "PLAIN",
            plain_challenge: true,
            ..smtp_mock_plain()
        };
        let (port, handle) = spawn_server(move |stream| mock_smtp(stream, mock));
        let cfg = cfg_for(port, "none", 0, "none");
        send_mail(&cfg, "recipient@example.org", b"Subject: x\r\n\r\nhi\r\n")
            .expect("send_mail should succeed after 334 challenge");
        let cap = handle.join().expect("mock thread").expect("accepted");

        // Initial response token + the token re-sent after the 334 challenge.
        assert_eq!(
            cap.auth_continuations.len(),
            2,
            "{:?}",
            cap.auth_continuations
        );
        for token in &cap.auth_continuations {
            assert_eq!(
                decode_plain(token),
                Some((TEST_LOGIN.to_string(), TEST_PASSWORD.to_string()))
            );
        }
        assert!(cap.saw_quit);
    }

    #[test]
    fn smtp_auth_login_fallback_decodes_credentials() {
        let mock = SmtpMock {
            mechanisms: "LOGIN",
            ..smtp_mock_plain()
        };
        let (port, handle) = spawn_server(move |stream| mock_smtp(stream, mock));
        let cfg = cfg_for(port, "none", 0, "none");
        send_mail(&cfg, "recipient@example.org", b"Subject: x\r\n\r\nhi\r\n")
            .expect("send_mail should succeed via AUTH LOGIN");
        let cap = handle.join().expect("mock thread").expect("accepted");

        assert!(cap.commands.iter().any(|c| c == "AUTH LOGIN"));
        assert!(
            !cap.commands.iter().any(|c| c.starts_with("AUTH PLAIN")),
            "PLAIN must not be used when not advertised"
        );
        assert_eq!(cap.auth_continuations.len(), 2);
        assert_eq!(decode_b64(&cap.auth_continuations[0]), TEST_LOGIN);
        assert_eq!(decode_b64(&cap.auth_continuations[1]), TEST_PASSWORD);
        assert!(cap.saw_quit);
    }

    #[test]
    fn smtp_auth_535_is_reported_as_auth_failure_without_leaking_secret() {
        let (port, handle) = spawn_server(move |stream| mock_smtp(stream, smtp_mock_plain()));
        let mut cfg = cfg_for(port, "none", 0, "none");
        const WRONG: &str = "wrong-secret-P@ssw0rd";
        cfg.password = WRONG.to_string();
        let err = send_mail(&cfg, "recipient@example.org", b"Subject: x\r\n\r\nhi\r\n")
            .expect_err("535 must fail");

        assert!(err.starts_with("认证失败"), "err: {err}");
        assert!(err.contains("535"), "err: {err}");
        assert!(err.contains("Authentication failed"), "err: {err}");
        assert!(!err.contains(WRONG), "password leaked: {err}");
        assert!(
            !err.contains(&BASE64.encode(WRONG)),
            "base64 password leaked: {err}"
        );

        // Protocol/auth failures trigger a best-effort QUIT; DATA is never reached.
        let cap = handle.join().expect("mock thread").expect("accepted");
        assert!(cap.saw_quit, "QUIT should be attempted after auth failure");
        assert!(!cap.commands.iter().any(|c| c == "DATA"));
    }

    #[test]
    fn smtp_auth_error_echoing_credentials_is_redacted() {
        // A misbehaving/malicious server reflects the attempted credential in its 535.
        let mock = SmtpMock {
            echo_attempted_secret: true,
            ..smtp_mock_plain()
        };
        let (port, handle) = spawn_server(move |stream| mock_smtp(stream, mock));
        let mut cfg = cfg_for(port, "none", 0, "none");
        const WRONG: &str = "wrong-echo-secret-P@ss";
        cfg.password = WRONG.to_string();
        let err = send_mail(&cfg, "recipient@example.org", b"Subject: x\r\n\r\nhi\r\n")
            .expect_err("535 must fail");

        assert!(err.starts_with("认证失败"), "err: {err}");
        assert!(err.contains("535"), "err: {err}");
        assert!(!err.contains(WRONG), "raw password leaked: {err}");
        assert!(
            !err.contains(&BASE64.encode(WRONG)),
            "base64 password leaked: {err}"
        );
        // The server did echo it, so redaction must have replaced it.
        let cap = handle.join().expect("mock thread").expect("accepted");
        assert!(cap.saw_quit);
        assert!(
            err.contains("***"),
            "expected redacted marker in error: {err}"
        );
    }

    #[test]
    fn smtp_starttls_rejection_is_reported_with_server_response() {
        let mock = SmtpMock {
            reject_starttls: true,
            ..smtp_mock_plain()
        };
        let (port, handle) = spawn_server(move |stream| mock_smtp(stream, mock));
        let cfg = cfg_for(port, "starttls", 0, "none");
        let err = send_mail(&cfg, "recipient@example.org", b"Subject: x\r\n\r\nhi\r\n")
            .expect_err("454 on STARTTLS must fail");

        assert!(err.contains("STARTTLS"), "err: {err}");
        assert!(err.contains("454"), "err: {err}");
        assert!(err.contains("TLS not available"), "err: {err}");
        let cap = handle.join().expect("mock thread").expect("accepted");
        assert!(cap.commands.iter().any(|c| c == "STARTTLS"));
        assert!(cap.saw_quit);
    }

    #[test]
    fn smtp_starttls_not_advertised_fails_fast_without_sending_auth() {
        let mock = SmtpMock {
            advertise_starttls: false,
            ..smtp_mock_plain()
        };
        let (port, handle) = spawn_server(move |stream| mock_smtp(stream, mock));
        let cfg = cfg_for(port, "starttls", 0, "none");
        let err = send_mail(&cfg, "recipient@example.org", b"Subject: x\r\n\r\nhi\r\n")
            .expect_err("missing STARTTLS capability must fail fast");

        assert!(err.contains("未在 EHLO 中声明 STARTTLS"), "err: {err}");
        assert!(err.contains("ssl/465"), "err: {err}");
        let cap = handle.join().expect("mock thread").expect("accepted");
        assert!(
            !cap.commands.iter().any(|c| c == "STARTTLS"),
            "STARTTLS must not be sent when not advertised: {:?}",
            cap.commands
        );
        assert!(
            !cap.commands.iter().any(|c| c.starts_with("AUTH ")),
            "credentials must not be sent over a connection that stayed plaintext: {:?}",
            cap.commands
        );
        assert!(cap.saw_quit);
    }

    #[test]
    fn smtp_tls_handshake_failure_is_classified_as_tls_error() {
        // Speaks plaintext where rustls expects a TLS ServerHello.
        let (port, handle) = spawn_server(|stream| {
            let mut writer = stream;
            let _ = writer.write_all(b"220 this is a plaintext server, not TLS\r\n");
            let _ = writer.flush();
            thread::sleep(Duration::from_millis(80));
        });
        let cfg = cfg_for(port, "ssl", 0, "none");
        let err = send_mail(&cfg, "recipient@example.org", b"Subject: x\r\n\r\nhi\r\n")
            .expect_err("TLS handshake against plaintext must fail");
        assert!(err.starts_with("TLS 错误"), "err: {err}");
        assert!(err.contains("握手"), "err: {err}");
        assert!(err.contains("127.0.0.1"), "err: {err}");
        let _ = handle.join();
    }

    #[test]
    fn send_mail_validates_inputs_before_connecting() {
        let base = cfg_for(1, "none", 0, "none");
        let good_to = "recipient@example.org";
        let good_msg = b"Subject: x\r\n\r\nhi\r\n";

        // SMTP command injection attempts in recipient / sender must be rejected.
        let err = send_mail(
            &base,
            "victim@example.com>\r\nRCPT TO:<evil@example.com",
            good_msg,
        )
        .expect_err("recipient with CRLF must be rejected");
        assert!(
            err.contains("收件人") && err.contains("非法字符"),
            "err: {err}"
        );

        let err = send_mail(&base, "not-an-email", good_msg).expect_err("missing @");
        assert!(
            err.contains("收件人") && err.contains("格式无效"),
            "err: {err}"
        );

        let err = send_mail(&base, "user@localhost", good_msg).expect_err("domain without dot");
        assert!(err.contains("点号"), "err: {err}");

        let mut bad = base.clone();
        bad.address = "sender@example.com\r\nRCPT TO:<x@example.com>".to_string();
        let err = send_mail(&bad, good_to, good_msg).expect_err("sender with CRLF");
        assert!(
            err.contains("发件人") && err.contains("非法字符"),
            "err: {err}"
        );

        let mut bad = base.clone();
        bad.smtp_security = "tls".to_string();
        let err = send_mail(&bad, good_to, good_msg).expect_err("invalid security");
        assert!(
            err.contains("安全模式无效") && err.contains("tls"),
            "err: {err}"
        );

        let mut bad = base.clone();
        bad.smtp_host = "smtp://smtp.example.com".to_string();
        let err = send_mail(&bad, good_to, good_msg).expect_err("host with scheme");
        assert!(err.contains("服务器地址"), "err: {err}");

        let mut bad = base.clone();
        bad.smtp_host = "smtp.example.com:465".to_string();
        let err = send_mail(&bad, good_to, good_msg).expect_err("host with port");
        assert!(err.contains("不应包含端口"), "err: {err}");

        let mut bad = base.clone();
        bad.smtp_port = 0;
        bad.smtp_host = "127.0.0.1".to_string();
        let err = send_mail(&bad, good_to, good_msg).expect_err("port 0");
        assert!(err.contains("端口无效"), "err: {err}");

        let mut bad = base.clone();
        bad.password = "bad\npassword".to_string();
        let err = send_mail(&bad, good_to, good_msg).expect_err("control char in password");
        assert!(
            err.contains("密码") && err.contains("控制字符"),
            "err: {err}"
        );
        assert!(!err.contains("bad\npassword"));

        let mut bad = base.clone();
        bad.password = String::new();
        let err = send_mail(&bad, good_to, good_msg).expect_err("empty password");
        assert!(err.contains("密码/授权码为空"), "err: {err}");
    }

    #[test]
    fn mailbox_validation_accepts_common_addresses_and_rejects_injection() {
        for good in [
            "user@example.com",
            "first.last+tag@sub.example.co.uk",
            "o'brien@example.org",
            "a_b-c%d@example.io",
        ] {
            assert!(
                validate_mailbox(good, "收件人").is_ok(),
                "should accept {good}"
            );
        }
        for bad in [
            "",
            "plain-address",
            "a@b",
            "a@b..com",
            "a@-b.com",
            "a@b-.com",
            "a b@example.com",
            "a@example.com\r\nRCPT TO:<x@y.com>",
            "a@example.com, b@example.com",
            "Name <a@example.com>",
            "a@@example.com",
            "a@example.com@example.com",
            "a@example.com\r\n.",
        ] {
            assert!(
                validate_mailbox(bad, "收件人").is_err(),
                "should reject {bad:?}"
            );
        }
    }

    #[test]
    fn smtp_data_builder_handles_edge_cases() {
        // Empty message still gets a well-formed terminator.
        assert_eq!(build_smtp_data(b""), b"\r\n.\r\n".to_vec());
        // A single dot line is dot-stuffed.
        assert_eq!(build_smtp_data(b"."), b"..\r\n.\r\n".to_vec());
        // Existing CRLF is not doubled; missing final CRLF is added.
        assert_eq!(build_smtp_data(b"a\r\nb"), b"a\r\nb\r\n.\r\n".to_vec());
        // Bare LF, bare CR and CRLF all become CRLF; dots are stuffed only at line start.
        assert_eq!(
            build_smtp_data(b"x\ny\rz\r\n.w\r\n...\r\n"),
            b"x\r\ny\r\nz\r\n..w\r\n....\r\n.\r\n".to_vec()
        );
        // Non-UTF8 bytes pass through untouched (besides CR/LF handling).
        assert_eq!(
            build_smtp_data(b"\x00\xff\xfe\r\n"),
            b"\x00\xff\xfe\r\n.\r\n".to_vec()
        );
    }

    #[test]
    fn parse_smtp_caps_accepts_auth_and_legacy_auth_equals_forms() {
        let reply = SmtpReply {
            code: 250,
            lines: vec![
                "mock.local".into(),
                "AUTH=PLAIN LOGIN".into(),
                "STARTTLS".into(),
                "8BITMIME".into(),
            ],
        };
        let caps = parse_smtp_caps(&reply);
        assert!(caps.auth.contains(&"PLAIN".to_string()));
        assert!(caps.auth.contains(&"LOGIN".to_string()));
        assert!(caps.starttls);

        let reply = SmtpReply {
            code: 250,
            lines: vec!["mock.local".into(), "AUTH LOGIN".into(), "SIZE 100".into()],
        };
        let caps = parse_smtp_caps(&reply);
        assert_eq!(caps.auth, vec!["LOGIN".to_string()]);
        assert!(!caps.starttls);
    }

    // ======================= IMAP tests =======================

    #[test]
    fn imap_full_session_flow_with_id_and_literals() {
        let mock = ImapMock {
            chunked: true,
            ..ImapMock::default()
        };
        let (port, handle) = spawn_server(move |stream| mock_imap(stream, mock));
        let cfg = cfg_for(0, "none", port, "none");
        let mut session = ImapSession::connect(&cfg).expect("IMAP connect");

        assert_eq!(
            session.mailbox_status().expect("STATUS"),
            (777, 42),
            "STATUS should report (UIDVALIDITY, UIDNEXT)"
        );
        assert_eq!(
            session.search_since("22-Dec-2026").expect("search since"),
            vec![5, 9, 12],
            "ESEARCH must be ignored and SEARCH UIDs returned"
        );
        assert_eq!(
            session.search_uids_from(20).expect("search from"),
            vec![25, 30, 33],
            "multiple SEARCH lines must be merged"
        );
        assert_eq!(
            session.search_since("01-Jan-2000").expect("empty search"),
            Vec::<u64>::new(),
            "empty * SEARCH means no matches"
        );

        // Client-side validation must refuse before touching the server.
        let bad_date = session.search_since("22-Dec-2026 (ALL)").unwrap_err();
        assert!(bad_date.contains("搜索日期格式非法"), "err: {bad_date}");
        assert!(session.search_uids_from(0).is_err());

        let headers = session.fetch_headers(12).expect("fetch headers");
        assert_eq!(headers, HEADER_LITERAL);
        let message = session.fetch_message(25).expect("fetch message");
        assert_eq!(message, MESSAGE_LITERAL);

        // Existing UID, but the server returns no literal: must be an error.
        let missing = session.fetch_headers(999).expect_err("missing literal");
        assert!(missing.contains("999"), "err: {missing}");
        assert!(missing.contains("literal"), "err: {missing}");

        assert!(session.fetch_message(0).is_err());

        session.logout();
        // After logout the session fails cleanly instead of panicking.
        assert!(session.mailbox_status().is_err());

        let cap = handle
            .join()
            .expect("mock IMAP thread panicked")
            .expect("mock IMAP never accepted a connection");

        assert_eq!(
            cap.login_args,
            Some((TEST_LOGIN.to_string(), TEST_PASSWORD.to_string())),
            "LOGIN quoted-string must round-trip login/password"
        );
        assert_eq!(
            cap.id_command.as_deref(),
            Some(ID_COMMAND_ARGS),
            "RFC 2971 ID payload must match exactly"
        );
        assert_eq!(
            cap.status_command.as_deref(),
            Some("\"INBOX\" (UIDVALIDITY UIDNEXT)")
        );
        assert_eq!(
            cap.search_commands,
            vec![
                "SINCE 22-Dec-2026".to_string(),
                "UID 20:*".to_string(),
                "SINCE 01-Jan-2000".to_string()
            ]
        );
        assert_eq!(
            cap.fetch_commands,
            vec![
                "12 (BODY.PEEK[HEADER.FIELDS (FROM SUBJECT DATE MESSAGE-ID AUTO-SUBMITTED X-BOXFUTURE PRECEDENCE X-AUTOREPLY X-AUTORESPOND)])".to_string(),
                "25 (BODY.PEEK[])".to_string(),
                "999 (BODY.PEEK[HEADER.FIELDS (FROM SUBJECT DATE MESSAGE-ID AUTO-SUBMITTED X-BOXFUTURE PRECEDENCE X-AUTOREPLY X-AUTORESPOND)])".to_string(),
            ]
        );
        assert!(cap.logged_in && cap.selected && cap.logged_out);

        // Tags are strictly increasing A001, A002, ... and the command order is the
        // required flow: CAPABILITY, LOGIN, CAPABILITY, ID, SELECT, ...
        for (i, command) in cap.commands.iter().enumerate() {
            assert!(
                command.starts_with(&format!("A{:03} ", i + 1)),
                "unexpected tag order: {:?}",
                cap.commands
            );
        }
        assert_eq!(cap.commands[0], "A001 CAPABILITY");
        assert!(
            cap.commands[1].starts_with("A002 LOGIN \""),
            "{:?}",
            cap.commands[1]
        );
        assert_eq!(cap.commands[2], "A003 CAPABILITY");
        assert!(
            cap.commands[3].starts_with("A004 ID ("),
            "{:?}",
            cap.commands[3]
        );
        assert_eq!(cap.commands[4], "A005 SELECT \"INBOX\"");
    }

    #[test]
    fn imap_fetch_with_multiple_literals_picks_the_largest() {
        let (port, handle) = spawn_server(move |stream| mock_imap(stream, ImapMock::default()));
        let cfg = cfg_for(0, "none", port, "none");
        let mut session = ImapSession::connect(&cfg).expect("IMAP connect");
        let message = session
            .fetch_message(30)
            .expect("two literals in one FETCH should yield the largest");
        assert_eq!(message, MESSAGE_LITERAL);
        session.logout();

        let cap = handle.join().expect("mock thread").expect("accepted");
        assert!(
            cap.fetch_commands.iter().any(|c| c == "30 (BODY.PEEK[])"),
            "fetch commands: {:?}",
            cap.fetch_commands
        );
    }

    #[test]
    fn imap_esearch_only_search_response_is_reported_not_silently_empty() {
        let (port, handle) = spawn_server(move |stream| mock_imap(stream, ImapMock::default()));
        let cfg = cfg_for(0, "none", port, "none");
        let mut session = ImapSession::connect(&cfg).expect("IMAP connect");
        let err = session
            .search_since("03-Jan-2000")
            .expect_err("ESEARCH-only reply must not be treated as an empty result");
        assert!(err.contains("没有 * SEARCH 结果行"), "err: {err}");
        session.logout();

        let cap = handle.join().expect("mock thread").expect("accepted");
        assert_eq!(cap.search_commands, vec!["SINCE 03-Jan-2000".to_string()]);
    }

    #[test]
    fn imap_without_id_capability_does_not_send_id() {
        let mock = ImapMock {
            advertise_id: false,
            require_id_before_select: false,
            ..ImapMock::default()
        };
        let (port, handle) = spawn_server(move |stream| mock_imap(stream, mock));
        let cfg = cfg_for(0, "none", port, "none");
        let mut session = ImapSession::connect(&cfg).expect("IMAP connect without ID");
        assert_eq!(session.mailbox_status().unwrap(), (777, 42));
        session.logout();

        let cap = handle.join().expect("mock thread").expect("accepted");
        assert!(cap.logged_in && cap.selected && cap.logged_out);
        assert!(
            cap.id_command.is_none(),
            "ID must not be sent when the server does not advertise it"
        );
        assert!(
            !cap.commands.iter().any(|c| c.contains(" ID (")),
            "commands: {:?}",
            cap.commands
        );
    }

    #[test]
    fn imap_unsafe_login_error_mentions_id_and_authorization_code() {
        // Server does not advertise ID, but refuses SELECT with Unsafe Login.
        let mock = ImapMock {
            advertise_id: false,
            require_id_before_select: true,
            ..ImapMock::default()
        };
        let (port, handle) = spawn_server(move |stream| mock_imap(stream, mock));
        let cfg = cfg_for(0, "none", port, "none");
        let err = imap_connect_err(&cfg);

        assert!(err.contains("SELECT"), "err: {err}");
        assert!(err.contains("Unsafe Login"), "err: {err}");
        assert!(err.contains("ID"), "err: {err}");
        assert!(err.contains("授权码"), "err: {err}");

        let cap = handle.join().expect("mock thread").expect("accepted");
        assert!(cap.id_command.is_none());
        assert!(!cap.selected);
    }

    #[test]
    fn imap_wrong_password_is_auth_failure_without_secret_leak() {
        let (port, handle) = spawn_server(move |stream| mock_imap(stream, ImapMock::default()));
        let mut cfg = cfg_for(0, "none", port, "none");
        const WRONG: &str = "wrong-secret-123";
        cfg.password = WRONG.to_string();
        let err = imap_connect_err(&cfg);

        assert!(err.starts_with("认证失败"), "err: {err}");
        assert!(err.contains("NO"), "err: {err}");
        assert!(err.contains("Invalid credentials"), "err: {err}");
        assert!(!err.contains(WRONG), "password leaked: {err}");
        assert!(
            !err.contains(&BASE64.encode(WRONG)),
            "encoded password leaked: {err}"
        );

        let cap = handle.join().expect("mock thread").expect("accepted");
        assert_eq!(
            cap.login_args,
            Some((TEST_LOGIN.to_string(), WRONG.to_string()))
        );
        assert!(!cap.selected, "SELECT must not run after failed LOGIN");
        assert!(cap.id_command.is_none());
    }

    #[test]
    fn imap_login_error_echoing_password_is_redacted() {
        // A misbehaving/malicious server reflects the attempted password in its NO.
        let mock = ImapMock {
            echo_password_on_login_failure: true,
            ..ImapMock::default()
        };
        let (port, handle) = spawn_server(move |stream| mock_imap(stream, mock));
        let mut cfg = cfg_for(0, "none", port, "none");
        const WRONG: &str = "wrong-echo-secret-456";
        cfg.password = WRONG.to_string();
        let err = imap_connect_err(&cfg);

        assert!(err.starts_with("认证失败"), "err: {err}");
        assert!(!err.contains(WRONG), "raw password leaked: {err}");
        assert!(
            !err.contains(&BASE64.encode(WRONG)),
            "base64 password leaked: {err}"
        );
        assert!(
            err.contains("***"),
            "expected redacted marker in error: {err}"
        );

        let cap = handle.join().expect("mock thread").expect("accepted");
        assert_eq!(
            cap.login_args,
            Some((TEST_LOGIN.to_string(), WRONG.to_string()))
        );
        assert!(!cap.selected);
    }

    #[test]
    fn imap_id_rejection_returns_clear_error() {
        let mock = ImapMock {
            advertise_id: true,
            reject_id: true,
            ..ImapMock::default()
        };
        let (port, handle) = spawn_server(move |stream| mock_imap(stream, mock));
        let cfg = cfg_for(0, "none", port, "none");
        let err = imap_connect_err(&cfg);

        assert!(err.starts_with("协议错误"), "err: {err}");
        assert!(err.contains("RFC 2971"), "err: {err}");
        assert!(err.contains("ID command rejected"), "err: {err}");

        let cap = handle.join().expect("mock thread").expect("accepted");
        assert!(cap.logged_in);
        assert!(cap.id_command.is_some());
        assert!(!cap.selected);
    }

    #[test]
    fn imap_starttls_rejection_reports_server_response() {
        let mock = ImapMock {
            advertise_starttls: true,
            ..ImapMock::default()
        };
        let (port, handle) = spawn_server(move |stream| mock_imap(stream, mock));
        let cfg = cfg_for(0, "none", port, "starttls");
        let err = imap_connect_err(&cfg);

        assert!(err.contains("STARTTLS"), "err: {err}");
        assert!(err.contains("NO"), "err: {err}");
        assert!(err.contains("STARTTLS not available"), "err: {err}");

        let cap = handle.join().expect("mock thread").expect("accepted");
        // Greeting -> CAPABILITY -> STARTTLS; no LOGIN should be attempted before TLS.
        assert_eq!(cap.commands.len(), 2, "commands: {:?}", cap.commands);
        assert_eq!(cap.commands[0], "A001 CAPABILITY");
        assert_eq!(cap.commands[1], "A002 STARTTLS");
        assert!(!cap.logged_in);
    }

    #[test]
    fn imap_starttls_not_advertised_fails_fast_without_sending_credentials() {
        // imap.qq.com:143 behaves this way: CAPABILITY omits STARTTLS and the server
        // never answers the command, so we must fail on the capability check instead
        // of waiting for the 30-second I/O timeout.
        let (port, handle) = spawn_server(move |stream| mock_imap(stream, ImapMock::default()));
        let cfg = cfg_for(0, "none", port, "starttls");
        let err = imap_connect_err(&cfg);

        assert!(err.contains("未声明 STARTTLS 能力"), "err: {err}");
        assert!(err.contains("ssl/993"), "err: {err}");

        let cap = handle.join().expect("mock thread").expect("accepted");
        assert_eq!(cap.commands, vec!["A001 CAPABILITY".to_string()]);
        assert!(!cap.logged_in, "LOGIN must not be attempted in plaintext");
    }

    #[test]
    fn imap_fetch_literal_over_limit_is_rejected() {
        let (port, handle) = spawn_server(move |stream| mock_imap(stream, ImapMock::default()));
        let cfg = cfg_for(0, "none", port, "none");
        let mut session = ImapSession::connect(&cfg).expect("IMAP connect");
        let err = session
            .fetch_headers(100)
            .expect_err("oversized literal must be rejected");

        assert!(err.contains("literal 过大"), "err: {err}");
        assert!(err.contains("100"), "err: {err}");
        assert!(
            err.contains(&(HEADER_LITERAL_LIMIT + 1).to_string()),
            "err should mention the offending size: {err}"
        );

        // The server closed after sending the marker; drop the session without logout.
        drop(session);
        let cap = handle.join().expect("mock thread").expect("accepted");
        assert!(
            cap.fetch_commands
                .iter()
                .any(|c| c.starts_with("100 (BODY.PEEK[HEADER.FIELDS")),
            "fetch commands: {:?}",
            cap.fetch_commands
        );
    }

    #[test]
    fn parse_status_line_accepts_quoted_and_unquoted_mailbox() {
        assert_eq!(
            parse_status_line("* STATUS \"INBOX\" (UIDVALIDITY 777 UIDNEXT 42)"),
            Some((777, 42))
        );
        assert_eq!(
            parse_status_line("* STATUS INBOX (UIDVALIDITY 777 UIDNEXT 42)"),
            Some((777, 42))
        );
        assert_eq!(
            parse_status_line("* STATUS INBOX (UIDNEXT 42 UIDVALIDITY 777)"),
            Some((777, 42))
        );
        // Escaped quote in a quoted mailbox name must not confuse the parser.
        assert_eq!(
            parse_status_line("* STATUS \"IN\\\"BOX\" (UIDVALIDITY 1 UIDNEXT 2)"),
            Some((1, 2))
        );
        assert_eq!(parse_status_line("* STATUS INBOX (UIDVALIDITY 777)"), None);
        assert_eq!(parse_status_line("* OK [UIDVALIDITY 777] UIDs valid"), None);
        assert_eq!(
            parse_status_line("* STATUS INBOX (UIDVALIDITY abc UIDNEXT 42)"),
            None
        );
    }

    #[test]
    fn parse_search_line_collects_uids_and_ignores_other_responses() {
        assert_eq!(parse_search_line("* SEARCH 1 2 3"), Some(vec![1, 2, 3]));
        assert_eq!(parse_search_line("* SEARCH"), Some(Vec::new()));
        assert_eq!(parse_search_line("* SEARCH   "), Some(Vec::new()));
        assert_eq!(parse_search_line("* ESEARCH (TAG \"x\") UID COUNT 3"), None);
        assert_eq!(parse_search_line("* OK SEARCH completed"), None);
        // Defensive: non-numeric tokens are skipped rather than aborting the whole search.
        assert_eq!(parse_search_line("* SEARCH 5 X 7"), Some(vec![5, 7]));
    }

    #[test]
    fn parse_literal_marker_handles_variants() {
        assert_eq!(parse_literal_marker("* 1 FETCH (BODY[] {12}"), Some(12));
        assert_eq!(parse_literal_marker("* 1 FETCH (BODY[] {0}"), Some(0));
        assert_eq!(parse_literal_marker("* 1 FETCH (BODY[] {12+}"), Some(12));
        assert_eq!(parse_literal_marker("* 1 FETCH (BODY[]~{5}"), Some(5));
        assert_eq!(parse_literal_marker("no marker {abc}"), None);
        assert_eq!(parse_literal_marker("plain line"), None);
        assert_eq!(parse_literal_marker("trailing {12} junk"), None);
        // Absurd count: reported as usize::MAX so the per-command limit rejects it.
        assert_eq!(
            parse_literal_marker("x {999999999999999999999999999999999999}"),
            Some(usize::MAX)
        );
    }

    #[test]
    fn imap_quote_escapes_backslash_and_quote_and_rejects_controls() {
        assert_eq!(
            quote_imap_string("a\\b\"c", "密码/授权码").unwrap(),
            "\"a\\\\b\\\"c\""
        );
        assert_eq!(
            quote_imap_string(TEST_PASSWORD, "密码/授权码").unwrap(),
            "\"p@ss w0rd!\\\"\\\\中文\""
        );
        let err = quote_imap_string("secret\nvalue", "密码/授权码").unwrap_err();
        assert!(err.contains("控制字符"), "err: {err}");
        assert!(!err.contains("secret"), "credential leaked: {err}");
        assert!(quote_imap_string("", "密码/授权码")
            .unwrap_err()
            .contains("为空"));
    }

    #[test]
    fn imap_search_date_and_uid_validation() {
        assert!(validate_imap_date("22-Dec-2026").is_ok());
        assert!(validate_imap_date("01-Jan-2000").is_ok());
        assert!(validate_imap_date("").is_err());
        assert!(validate_imap_date("22-Dec-2026 (ALL)").is_err());
        assert!(validate_imap_date("22-Dec-2026\r\nA001 LOGOUT").is_err());
        assert!(validate_imap_date("22_Dec_2026").is_err());
        assert!(validate_uid(1, "x").is_ok());
        let err = validate_uid(0, "获取邮件").unwrap_err();
        assert!(err.contains("UID 必须 >= 1"), "err: {err}");
    }

    #[test]
    fn tls_config_builds_with_webpki_roots() {
        let config = build_tls_config().expect("rustls config with ring + webpki-roots");
        // The config owns the roots; just assert the builder succeeded and roots exist.
        let mut roots = RootCertStore::empty();
        roots
            .roots
            .extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        assert!(
            roots.roots.len() > 50,
            "expected a healthy Mozilla root set, got {}",
            roots.roots.len()
        );
        drop(config);
    }

    #[test]
    fn snippet_truncates_and_cleans_server_text() {
        let cleaned = snippet("  line1\r\nline2\t)\r\n", 400);
        assert_eq!(cleaned, "line1 line2 )");
        let long = "x".repeat(500);
        let truncated = snippet(&long, 10);
        assert_eq!(truncated.chars().count(), 11);
        assert!(truncated.ends_with('…'));
    }

    #[test]
    fn security_parser_accepts_only_documented_modes() {
        assert_eq!(parse_security("ssl", "SMTP").unwrap(), Security::Ssl);
        assert_eq!(
            parse_security(" STARTTLS ", "IMAP").unwrap(),
            Security::StartTls
        );
        assert_eq!(parse_security("none", "SMTP").unwrap(), Security::None);
        let err = parse_security("tls", "SMTP").unwrap_err();
        assert!(err.contains("安全模式无效"), "err: {err}");
    }
}
